// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A client of MySQL's client/server protocol (version 10 of the
//! handshake, 4.1 and later), as MySQL's and MariaDB's documentation
//! describe it: the text protocol, one statement at a time.
//!
//! What it never does, whatever the server asks: read a local file (`LOAD
//! DATA LOCAL`), or show the password as it is to one not known to be the
//! server meant.

use std::io::{self, Read, Write};
use std::net::TcpStream;

use nucleus_client::{Step, Stream};
use nucleus_crypto::{sha1, sha256};
use nucleus_sql::ext::{DataType, Error, Result, Row, Value};
use nucleus_sql_fdw::link::{Encrypt, Link, Target};

mod caps {
    pub const LONG_PASSWORD: u32 = 1;
    /// An `UPDATE` counts the rows found, not those that differ.
    pub const FOUND_ROWS: u32 = 1 << 1;
    pub const LONG_FLAG: u32 = 1 << 2;
    pub const CONNECT_WITH_DB: u32 = 1 << 3;
    pub const PROTOCOL_41: u32 = 1 << 9;
    pub const SSL: u32 = 1 << 11;
    pub const TRANSACTIONS: u32 = 1 << 13;
    pub const SECURE_CONNECTION: u32 = 1 << 15;
    pub const PLUGIN_AUTH: u32 = 1 << 19;
    pub const PLUGIN_AUTH_LENENC: u32 = 1 << 21;
    pub const DEPRECATE_EOF: u32 = 1 << 24;
}

/// The server's status: a transaction is open.
const IN_TRANSACTION: u16 = 1;
/// The most of one packet; one as long goes on in the next.
const PACKET: usize = 0xff_ffff;
/// The longest answer taken: MySQL's own limit of a packet.
const LONGEST: usize = 1 << 30;
/// Rows not wanted are read on to this many bytes, before their query is
/// ended instead.
const READ_ON: usize = 256 << 10;
/// `utf8mb4_general_ci`, which both systems have.
const UTF8MB4: u8 = 45;

/// What each session is set to: values come and go in one form, whatever
/// the server's defaults.  Backslashes are characters like any other in a
/// text, 0 is stored as 0, a value that does not fit is an error.
const SESSION: &str = "SET SESSION \
    sql_mode = 'STRICT_ALL_TABLES,STRICT_TRANS_TABLES,NO_BACKSLASH_ESCAPES,NO_AUTO_VALUE_ON_ZERO,\
ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION', \
    time_zone = '+00:00', autocommit = 0";

/// A connection.
pub struct Client {
    stream: Box<dyn Stream>,
    /// Read, not yet taken: from `at`.
    buffer: Vec<u8>,
    at: usize,
    sequence: u8,
    caps: u32,
    version: String,
    maria: bool,
    encrypted: bool,
    /// Logged in.
    within: bool,
    /// This connection's number, to end its query by.
    id: u32,
    status: u16,
    /// The columns of the rows on their way.
    columns: Option<Vec<Column>>,
    /// Bytes of rows read since the query.
    read: usize,
    /// A transaction was begun.
    begun: bool,
    /// Why it can do no more: what the server or the network did to it.
    lost: Option<Error>,
    /// How to connect again.
    again: Again,
}

/// What a second connection needs (to end the first one's query).
struct Again(Target);

/// A result's column: what decides how its value is read.
#[derive(Clone, Copy)]
struct Column {
    kind: u8,
    binary: bool,
}

const BIT: u8 = 16;

/// Reads a packet's fields; past its end, an error.
struct Fields<'a>(&'a [u8]);

fn malformed() -> Error {
    Error::with_state("08P01", "MySQL: an answer that is not of its protocol")
}

impl<'a> Fields<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n).ok_or_else(malformed)?;
        self.0 = b;
        Ok(a)
    }

    fn number(&mut self, n: usize) -> Result<u64> {
        let b = self.take(n)?;
        Ok(b.iter().rev().fold(0, |a, b| a << 8 | u64::from(*b)))
    }

    fn until_nul(&mut self) -> Result<&'a [u8]> {
        let n = self.0.iter().position(|b| *b == 0).ok_or_else(malformed)?;
        let s = self.take(n)?;
        self.take(1)?;
        Ok(s)
    }

    /// A number of variable length; `None`: NULL's mark.
    fn length(&mut self) -> Result<Option<u64>> {
        Ok(Some(match self.number(1)? {
            n @ 0..=0xfa => n,
            0xfb => return Ok(None),
            0xfc => self.number(2)?,
            0xfd => self.number(3)?,
            0xfe => self.number(8)?,
            _ => return Err(malformed()),
        }))
    }

    fn text(&mut self) -> Result<Option<&'a [u8]>> {
        match self.length()? {
            None => Ok(None),
            Some(n) => Ok(Some(
                self.take(usize::try_from(n).map_err(|_| malformed())?)?,
            )),
        }
    }
}

fn put_text(out: &mut Vec<u8>, s: &[u8]) {
    match s.len() {
        n @ 0..=0xfa => out.push(n as u8),
        n @ 0xfb..=0xffff => {
            out.push(0xfc);
            out.extend_from_slice(&(n as u16).to_le_bytes());
        }
        n => {
            out.push(0xfe);
            out.extend_from_slice(&(n as u64).to_le_bytes());
        }
    }
    out.extend_from_slice(s);
}

/// `mysql_native_password`'s answer: SHA1(password) XOR SHA1(nonce,
/// SHA1(SHA1(password))).
fn native(password: &[u8], nonce: &[u8]) -> Vec<u8> {
    if password.is_empty() {
        return Vec::new();
    }
    let once = sha1(password);
    let twice = sha1(&once);
    let mask = sha1(&[nonce, &twice].concat());
    once.iter().zip(mask).map(|(a, b)| a ^ b).collect()
}

/// `caching_sha2_password`'s answer: SHA256(password) XOR
/// SHA256(SHA256(SHA256(password)), nonce).
fn caching(password: &[u8], nonce: &[u8]) -> Vec<u8> {
    if password.is_empty() {
        return Vec::new();
    }
    let once = sha256(password);
    let mask = sha256(&[&sha256(&once)[..], nonce].concat());
    once.iter().zip(mask).map(|(a, b)| a ^ b).collect()
}

/// The SQLSTATE nucleus gives an error of the server.
fn state(number: u64, theirs: &str) -> &str {
    match number {
        1045 | 1698 => "28P01",
        1044 | 1142 | 1143 | 1227 | 1370 => "42501",
        1049 => "3D000",
        1146 | 1051 => "42P01",
        1054 => "42703",
        1062 | 1586 => "23505",
        1048 | 1364 => "23502",
        1216 | 1217 | 1451 | 1452 => "23503",
        3819 | 4025 => "23514",
        1264 | 1690 => "22003",
        1406 => "22001",
        1292 | 1366 => "22P02",
        1205 | 3572 => "55P03",
        1020 | 1213 => "40001",
        1290 | 1792 | 1836 => "25006",
        1267 | 1270 | 1271 => "42P22",
        1317 | 1969 | 3024 => "57014",
        1040 | 1203 | 1226 => "53300",
        1053 => "57P01",
        _ => match theirs {
            // (Its "general error" says nothing.)
            "HY000" | "" => "HV000",
            s => s,
        },
    }
}

/// An error packet, its first byte taken; whether it ended the
/// transaction.
fn refusal(p: &[u8]) -> (Error, bool) {
    let mut f = Fields(p);
    let number = f.number(2).unwrap_or(0);
    let mut theirs = "";
    if f.0.first() == Some(&b'#') && f.0.len() >= 6 {
        theirs = std::str::from_utf8(&f.0[1..6]).unwrap_or("");
        f.0 = &f.0[6..];
    }
    let said = String::from_utf8_lossy(f.0);
    (
        Error::with_state(state(number, theirs), format!("MySQL: {said} ({number})")),
        // A deadlock's loser is rolled back whole.
        matches!(number, 1213 | 1053),
    )
}

impl Client {
    /// Connects to `to` and logs in.
    pub fn connect(to: &Target) -> Result<Client> {
        let tcp = to.tcp()?;
        let kept = tcp.try_clone().map_err(|e| to.failed(&e))?;
        to.progress.at(Step::Protocol);
        let mut c = Client {
            stream: Box::new(tcp),
            buffer: Vec::new(),
            at: 0,
            sequence: 0,
            caps: 0,
            version: String::new(),
            maria: false,
            encrypted: false,
            within: false,
            id: 0,
            status: 0,
            columns: None,
            read: 0,
            begun: false,
            lost: None,
            again: Again(Target {
                host: to.host.clone(),
                database: to.database.clone(),
                user: to.user.clone(),
                password: to.password.clone(),
                encrypt: to.encrypt.clone(),
                addresses: to.addresses.clone(),
                progress: Default::default(),
                ..*to
            }),
        };
        c.greet(to, &kept)?;
        c.within = true;
        to.progress.at(Step::Login);
        c.execute("SET NAMES utf8mb4")?;
        c.execute(SESSION)?;
        // (Not in one statement with the others: a server may refuse it.)
        c.execute("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")?;
        kept.set_read_timeout(Some(to.read_timeout))
            .map_err(|e| to.failed(&e))?;
        Ok(c)
    }

    fn greet(&mut self, to: &Target, tcp: &TcpStream) -> Result<()> {
        let hello = self.packet()?;
        if hello.first() == Some(&0xff) {
            return Err(refusal(&hello[1..]).0);
        }
        let mut f = Fields(&hello);
        if f.number(1)? != 10 {
            return Err(Error::feature(
                "MySQL: a server of a release before 3.21, or not one of MySQL's",
            ));
        }
        let version = String::from_utf8_lossy(f.until_nul()?).into_owned();
        self.maria = version.contains("MariaDB");
        // (MariaDB says 5.5.5 before its own, for old replicas.)
        self.version = version.strip_prefix("5.5.5-").unwrap_or(&version).into();
        self.id = f.number(4)? as u32;
        let mut nonce = f.take(8)?.to_vec();
        f.take(1)?;
        let mut theirs = f.number(2)? as u32;
        f.take(1)?;
        self.status = f.number(2)? as u16;
        theirs |= (f.number(2)? as u32) << 16;
        let long = f.number(1)? as usize;
        f.take(10)?;
        nonce.extend_from_slice(f.take(long.saturating_sub(8).max(13))?);
        nonce.truncate(20);
        let mut plugin = match theirs & caps::PLUGIN_AUTH {
            0 => "mysql_native_password".to_string(),
            _ => String::from_utf8_lossy(f.until_nul().unwrap_or(f.0)).into_owned(),
        };
        let needed = caps::PROTOCOL_41 | caps::SECURE_CONNECTION | caps::PLUGIN_AUTH;
        if theirs & needed != needed {
            return Err(Error::feature(format!(
                "MySQL {}: a release before 5.5.7, whose logins are not taken",
                self.version
            )));
        }
        self.caps = needed
            | (theirs
                & (caps::LONG_PASSWORD
                    | caps::FOUND_ROWS
                    | caps::LONG_FLAG
                    | caps::TRANSACTIONS
                    | caps::PLUGIN_AUTH_LENENC
                    | caps::DEPRECATE_EOF));
        if to.database.is_some() {
            self.caps |= caps::CONNECT_WITH_DB;
        }
        let offered = theirs & caps::SSL != 0;
        let tls = match &to.encrypt {
            Encrypt::Must(_) if !offered => {
                return Err(Error::with_state(
                    "08001",
                    format!(
                        "{}:{}: the server offers no TLS: nothing was sent to it",
                        to.host, to.port
                    ),
                ));
            }
            Encrypt::Must(t) => Some(t),
            Encrypt::IfOffered(t) => offered.then_some(t),
            Encrypt::No => None,
        };
        let mut head = Vec::new();
        if tls.is_some() {
            self.caps |= caps::SSL;
        }
        head.extend_from_slice(&self.caps.to_le_bytes());
        head.extend_from_slice(&(LONGEST as u32).to_le_bytes());
        head.push(UTF8MB4);
        head.extend_from_slice(&[0; 23]);
        if let Some(t) = tls {
            self.send(&head)?;
            // Said before the encryption, it would pass for said within it.
            if self.at != self.buffer.len() {
                return Err(malformed());
            }
            let tcp = tcp.try_clone().map_err(|e| to.failed(&e))?;
            self.stream = to.encrypted(tcp, &**t)?.stream;
            self.encrypted = true;
        }
        let password = to.password.clone().unwrap_or_default();
        let first = match plugin.as_str() {
            "mysql_native_password" => native(password.as_bytes(), &nonce),
            "caching_sha2_password" => caching(password.as_bytes(), &nonce),
            // The server then asks for the user's own way.
            _ => {
                plugin = "caching_sha2_password".into();
                caching(password.as_bytes(), &nonce)
            }
        };
        let mut p = head;
        p.extend_from_slice(to.user.as_bytes());
        p.push(0);
        // (Up to 32 bytes: either form's length is one byte.)
        put_text(&mut p, &first);
        if let Some(d) = &to.database {
            p.extend_from_slice(d.as_bytes());
            p.push(0);
        }
        p.extend_from_slice(plugin.as_bytes());
        p.push(0);
        self.send(&p)?;
        self.log_in(to, password.as_bytes(), plugin)
    }

    /// Answers what the server asks until it lets in or refuses.
    fn log_in(&mut self, to: &Target, password: &[u8], mut plugin: String) -> Result<()> {
        // (No login takes more steps.)
        for _ in 0..8 {
            let p = self.packet()?;
            match p.split_first().ok_or_else(malformed)? {
                (0x00, rest) => {
                    self.ok(rest)?;
                    return Ok(());
                }
                (0xff, rest) => return Err(refusal(rest).0),
                (0xfe, []) => {
                    return Err(Error::feature(
                        "MySQL: the user's password is of a release before 4.1, which protects \
                         nothing: set it anew",
                    ));
                }
                (0xfe, rest) => {
                    let mut f = Fields(rest);
                    plugin = String::from_utf8_lossy(f.until_nul()?).into_owned();
                    let nonce = f.0.strip_suffix(&[0]).unwrap_or(f.0);
                    let answer = match plugin.as_str() {
                        "mysql_native_password" => native(password, nonce),
                        "caching_sha2_password" => caching(password, nonce),
                        "sha256_password" | "mysql_clear_password" => {
                            self.shown(to, password, &plugin)?
                        }
                        other => {
                            return Err(Error::feature(format!(
                                "MySQL: the user logs in by {other}, which is not supported"
                            ))
                            .with_hint(
                                "caching_sha2_password (MySQL) and mysql_native_password \
                                 (MariaDB) are.",
                            ));
                        }
                    };
                    self.send(&answer)?;
                }
                // The password's proof was enough; or it is asked for.
                (0x01, [3]) if plugin == "caching_sha2_password" => {}
                (0x01, [4]) if plugin == "caching_sha2_password" => {
                    let p = self.shown(to, password, &plugin)?;
                    self.send(&p)?;
                }
                _ => return Err(malformed()),
            }
        }
        Err(malformed())
    }

    /// The password as it is, where it may be shown.
    fn shown(&self, to: &Target, password: &[u8], plugin: &str) -> Result<Vec<u8>> {
        // `unverified` is an administrator's word for a login like this
        // one, but not for a way of logging in the server alone chose.
        let may = self.encrypted && (to.known || plugin != "mysql_clear_password");
        if !may {
            return Err(Error::insufficient_privilege(format!(
                "MySQL: {plugin} asks for the password itself, which goes over a checked, \
                 encrypted link alone"
            ))
            .with_hint("tls 'verify', with tls_ca or tls_pin for a certificate of your own."));
        }
        let mut p = password.to_vec();
        p.push(0);
        Ok(p)
    }

    fn broken(&mut self, e: &io::Error) -> Error {
        let e = self.again.0.failed(e);
        self.lost.get_or_insert(e.clone());
        self.columns = None;
        e
    }

    /// `n` bytes from the server, in the buffer from `at`.
    fn fill(&mut self, n: usize) -> io::Result<()> {
        if self.buffer.len() - self.at >= n {
            return Ok(());
        }
        self.buffer.drain(..self.at);
        self.at = 0;
        while self.buffer.len() < n {
            let have = self.buffer.len();
            // (What comes, as it comes: a length alone reserves nothing.)
            self.buffer
                .resize(have + (n - have).clamp(16 << 10, 1 << 20), 0);
            let r = self.stream.read(&mut self.buffer[have..]);
            self.buffer.truncate(have + *r.as_ref().unwrap_or(&0));
            match r {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Err(e) if e.kind() != io::ErrorKind::Interrupted => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }

    fn packet(&mut self) -> Result<Vec<u8>> {
        let mut whole = Vec::new();
        loop {
            self.fill(4).map_err(|e| self.broken(&e))?;
            let h = &self.buffer[self.at..self.at + 4];
            let n = usize::from(h[0]) | usize::from(h[1]) << 8 | usize::from(h[2]) << 16;
            if h[3] != self.sequence || whole.len() + n > LONGEST {
                let e = malformed();
                self.lost.get_or_insert(e.clone());
                return Err(e);
            }
            self.sequence = self.sequence.wrapping_add(1);
            self.at += 4;
            self.fill(n).map_err(|e| self.broken(&e))?;
            whole.extend_from_slice(&self.buffer[self.at..self.at + n]);
            self.at += n;
            if n < PACKET {
                return Ok(whole);
            }
        }
    }

    fn send(&mut self, p: &[u8]) -> Result<()> {
        let mut out = Vec::with_capacity(p.len() + 4);
        let mut rest = p;
        loop {
            let (now, later) = rest.split_at(rest.len().min(PACKET));
            out.extend_from_slice(&(now.len() as u32).to_le_bytes()[..3]);
            out.push(self.sequence);
            self.sequence = self.sequence.wrapping_add(1);
            out.extend_from_slice(now);
            rest = later;
            if now.len() < PACKET {
                break;
            }
        }
        let sent = self.stream.write_all(&out);
        sent.and_then(|()| self.stream.flush())
            .map_err(|e| self.broken(&e))
    }

    /// An `OK`, its first byte taken; the rows changed.
    fn ok(&mut self, p: &[u8]) -> Result<u64> {
        let mut f = Fields(p);
        let n = f.length()?.ok_or_else(malformed)?;
        f.length()?;
        self.status = f.number(2)? as u16;
        Ok(n)
    }

    fn refused(&mut self, p: &[u8]) -> Error {
        let (e, over) = refusal(p);
        self.columns = None;
        if over {
            self.lost = Some(e.clone());
        }
        e
    }

    /// Sends `sql`, and reads the head of its answer: the rows changed, or
    /// the columns of those to come.
    fn ask(&mut self, sql: &str) -> Result<u64> {
        if let Some(e) = &self.lost {
            return Err(e.clone());
        }
        self.sequence = 0;
        self.send(&[&[3], sql.as_bytes()].concat())?;
        let p = self.packet()?;
        match p.split_first().ok_or_else(malformed)? {
            (0x00, rest) => self.ok(rest),
            (0xff, rest) => Err(self.refused(rest)),
            // It asks for a file of this machine: never.
            (0xfb, _) => {
                let e = Error::insufficient_privilege(
                    "MySQL: the server asked for a file of this machine",
                );
                self.lost = Some(e.clone());
                Err(e)
            }
            _ => {
                let n = Fields(&p).length()?.ok_or_else(malformed)?;
                let mut cols = Vec::new();
                for _ in 0..n {
                    let p = self.packet()?;
                    let mut f = Fields(&p);
                    for _ in 0..6 {
                        f.text()?;
                    }
                    f.length()?;
                    let charset = f.number(2)?;
                    f.number(4)?;
                    let kind = f.number(1)? as u8;
                    cols.push(Column {
                        kind,
                        binary: charset == 63,
                    });
                }
                if self.caps & caps::DEPRECATE_EOF == 0 {
                    self.packet()?;
                }
                (self.columns, self.read) = (Some(cols), 0);
                Ok(0)
            }
        }
    }

    /// The next row's packet; `None` after the last.
    fn row_packet(&mut self) -> Result<Option<Vec<u8>>> {
        if self.columns.is_none() {
            return Ok(None);
        }
        let p = self.packet()?;
        self.read += p.len();
        match p.split_first().ok_or_else(malformed)? {
            (0xff, rest) => Err(self.refused(rest)),
            (0xfe, rest) if p.len() < PACKET => {
                self.columns = None;
                match self.caps & caps::DEPRECATE_EOF {
                    0 => {
                        let mut f = Fields(rest);
                        f.number(2)?;
                        self.status = f.number(2)? as u16;
                    }
                    _ => {
                        self.ok(rest)?;
                    }
                }
                Ok(None)
            }
            _ => Ok(Some(p)),
        }
    }

    /// Ends this connection's query, through another.
    fn end_query(&mut self) -> Result<()> {
        let mut other = Client::connect(&self.again.0)?;
        other.execute(&format!("KILL QUERY {}", self.id))?;
        let ended = loop {
            match self.row_packet() {
                Ok(Some(_)) => {}
                Ok(None) => break false,
                Err(e) if e.code == "57014" => break true,
                Err(e) => return Err(e),
            }
        };
        if !ended {
            // The query was over before: what ends may be the next one.
            match self.ask("DO 0") {
                Err(e) if e.code != "57014" => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }
}

/// A value of the text protocol as one of `t`.
fn value(b: Option<&[u8]>, c: Column, t: DataType) -> Result<Value> {
    let Some(b) = b else {
        return Ok(Value::Null);
    };
    if t == DataType::Bytea {
        return Ok(Value::Bytea(b.into()));
    }
    if c.kind == BIT {
        // Bits, the highest first.
        let n = b.iter().fold(0u64, |a, b| a << 8 | u64::from(*b));
        return Value::from_text(&n.to_string(), t);
    }
    let s = std::str::from_utf8(b).map_err(|_| {
        let e = Error::untranslatable(format!("MySQL: a value read as {t} is not text"));
        match c.binary {
            true => e.with_hint("Declare the foreign table's column as bytea."),
            false => e,
        }
    })?;
    // (In UTC, as the session is; read alone it would be the local one's.)
    let zoned = (t == DataType::TimestampTz).then(|| format!("{s}+00"));
    Value::from_text(zoned.as_deref().unwrap_or(s), t).map_err(|e| {
        if s.starts_with("0000-") || s.contains("-00") && t != DataType::Text {
            return e.with_hint(
                "MySQL keeps dates that are none (0000-00-00): declare the foreign table's \
                 column as text to read them.",
            );
        }
        if t == DataType::Time {
            return e.with_hint(
                "MySQL's TIME goes from -838 to 838 hours: declare the foreign table's column \
                 as interval to read them.",
            );
        }
        e
    })
}

impl Link for Client {
    fn release(&self) -> String {
        match self.maria {
            true => format!(
                "MariaDB {}",
                self.version.split("-MariaDB").next().unwrap_or_default()
            ),
            false => format!("MySQL {}", self.version),
        }
    }

    fn encrypted(&self) -> bool {
        self.encrypted
    }

    fn begin(&mut self, read_only: bool) -> Result<()> {
        self.ask(match read_only {
            true => "START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY",
            false => "START TRANSACTION WITH CONSISTENT SNAPSHOT",
        })?;
        self.begun = true;
        Ok(())
    }

    fn commit(&mut self) -> Result<()> {
        if self.begun && self.lost.is_none() {
            // The server may have ended it (a deadlock, a lock's timeout):
            // what was done since would be committed alone.
            self.ask("DO 0")?;
            if self.status & IN_TRANSACTION == 0 {
                let e = Error::serialization("MySQL: the server ended the transaction");
                self.lost = Some(e);
            }
        }
        self.begun = false;
        self.ask("COMMIT")?;
        Ok(())
    }

    fn rollback(&mut self) -> Result<()> {
        self.begun = false;
        self.ask("ROLLBACK").map(|_| ())
    }

    fn savepoint(&mut self, name: &str) -> Result<()> {
        self.ask(&format!("SAVEPOINT {name}")).map(|_| ())
    }

    fn rollback_to(&mut self, name: &str) -> Result<()> {
        let r = self.ask(&format!("ROLLBACK TO SAVEPOINT {name}"));
        if let Err(e) = &r {
            // It is gone, and the transaction with it.
            self.lost.get_or_insert(e.clone());
        }
        r.map(|_| ())
    }

    fn release_savepoint(&mut self, name: &str) -> Result<()> {
        self.ask(&format!("RELEASE SAVEPOINT {name}")).map(|_| ())
    }

    fn execute(&mut self, sql: &str) -> Result<u64> {
        let n = self.ask(sql)?;
        while self.row_packet()?.is_some() {}
        Ok(n)
    }

    fn query(&mut self, sql: &str) -> Result<()> {
        self.ask(sql).map(|_| ())
    }

    fn row(&mut self, types: &[DataType]) -> Result<Option<Row>> {
        let Some(p) = self.row_packet()? else {
            return Ok(None);
        };
        let cols = self.columns.as_deref().unwrap_or_default();
        if cols.len() != types.len() {
            return Err(malformed());
        }
        let mut f = Fields(&p);
        cols.iter()
            .zip(types)
            .map(|(c, t)| value(f.text()?, *c, *t))
            .collect::<Result<_>>()
            .map(Some)
    }

    fn abandon(&mut self) -> Result<()> {
        if let Some(e) = &self.lost {
            return Err(e.clone());
        }
        let from = self.read;
        while self.columns.is_some() {
            if self.read - from > READ_ON {
                return self.end_query();
            }
            self.row_packet()?;
        }
        Ok(())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if self.within && self.lost.is_none() && self.columns.is_none() {
            // COM_QUIT: else the server counts the client as lost.
            self.sequence = 0;
            let _ = self.send(&[1]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The answers, checked as a server checks them: from what it keeps
    /// (a double hash) and the nonce, not the password.
    #[test]
    fn a_password_is_proved() {
        let nonce = [7u8; 20];
        let a = native(b"secret", &nonce);
        let kept = sha1(&sha1(b"secret"));
        let mask = sha1(&[&nonce[..], &kept].concat());
        let once: Vec<u8> = a.iter().zip(mask).map(|(a, b)| a ^ b).collect();
        assert_eq!(sha1(&once), kept);
        let a = caching(b"secret", &nonce);
        let kept = sha256(&sha256(b"secret"));
        let mask = sha256(&[&kept[..], &nonce].concat());
        let once: Vec<u8> = a.iter().zip(mask).map(|(a, b)| a ^ b).collect();
        assert_eq!(sha256(&once), kept);
        assert!(native(b"", &nonce).is_empty() && caching(b"", &nonce).is_empty());
    }

    #[test]
    fn packets_cut_short_are_errors() {
        for p in [&[][..], &[0xfc, 1], &[0xfe, 1, 2], &[5, b'a'], &[0xff]] {
            assert!(Fields(p).text().is_err(), "{p:?}");
        }
        assert_eq!(Fields(&[0xfb]).text().unwrap(), None);
        assert_eq!(Fields(&[1, b'a', 9]).text().unwrap(), Some(&b"a"[..]));
        let (e, over) = refusal(b"\xbd\x04#40001Deadlock found");
        assert_eq!((e.code, over), ("40001", true));
        assert_eq!(refusal(b"\x01").0.code, "HV000");
    }

    #[test]
    fn bits_and_none_dates() {
        let c = |kind| Column {
            kind,
            binary: false,
        };
        let v = |b: &[u8], k, t| value(Some(b), c(k), t);
        assert_eq!(v(&[1, 2], BIT, DataType::BigInt).unwrap(), Value::Int(258));
        assert_eq!(v(&[1], BIT, DataType::Bool).unwrap(), Value::Bool(true));
        let e = v(b"0000-00-00", 10, DataType::Date).unwrap_err();
        assert!(e.hint.unwrap().contains("as text"));
        assert!(v(&[0xff], 253, DataType::Text).is_err());
    }
}
