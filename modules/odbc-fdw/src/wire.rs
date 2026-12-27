// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! What a server and the bridge say to each other: one message, one
//! answer.  A message is its length (4 bytes, the lowest first), its kind
//! (1 byte) and its fields; a text is its length and its UTF-8.
//!
//! A statement is SQL with marks in it for what each system writes in its
//! own way, or is not to be read as SQL at all: names, constants (bound as
//! parameters, never part of the text), how many rows are wanted.  What a
//! mark holds is in hexadecimal, so nothing in a name or a constant can
//! end it.

use std::io::{self, Read, Write};

/// The protocol's version.
pub const VERSION: u16 = 1;
/// The bridge's port.
pub const PORT: u16 = 20050;
/// The longest message.
pub const LONGEST: usize = 256 << 20;
/// The longest first message: from someone nobody knows yet.
pub const LONGEST_LOGIN: usize = 64 << 10;

/// From the server to the bridge.
#[derive(Clone, Debug, PartialEq)]
pub enum Ask {
    /// The first: the source, by the name the bridge has for it, and whose
    /// login there.
    Login {
        /// The protocol's version.
        version: u16,
        /// The source.
        source: String,
        /// The user.
        user: String,
        /// The password.
        password: String,
        /// How long an answer may take, in milliseconds.
        wait: u32,
    },
    /// Commits.
    Commit,
    /// Rolls back.
    Rollback,
    /// Sets a savepoint, goes back to it.
    Savepoint(String),
    /// Back to one.
    RollbackTo(String),
    /// Runs a statement: answered by [`Tell::Done`].
    Execute(String),
    /// A query: answered by its first [`Tell::Rows`].
    Query(String),
    /// More of its rows.
    More,
    /// No more of them.
    Close,
    /// The columns of a table, or of all of a schema's: rows as a query's.
    Columns {
        /// The schema.
        schema: Option<String>,
        /// The table.
        table: Option<String>,
    },
}

/// A value on its way.
#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    /// None.
    Null,
    /// As a text.
    Text(String),
    /// Bytes.
    Bytes(Vec<u8>),
    /// A floating-point number.
    Float(f64),
}

/// From the bridge to the server.
#[derive(Clone, Debug, PartialEq)]
pub enum Tell {
    /// Logged in: the system and its release; whether it has transactions.
    Ready {
        /// `Oracle 23.5`.
        release: String,
        /// Whether it has transactions.
        transactions: bool,
    },
    /// Done; the rows changed.
    Done(u64),
    /// Rows, of `width` values each; whether they are the last.
    Rows {
        /// No more come.
        last: bool,
        /// Values of a row.
        width: u32,
        /// The rows' values, one row after the other.
        cells: Vec<Cell>,
    },
    /// An error: the driver's SQLSTATE and number (0: none), its words.
    /// `gone`: nothing more can be asked.
    Failed {
        /// SQLSTATE, as ODBC has it.
        state: String,
        /// The system's own number.
        number: i32,
        /// The message.
        message: String,
        /// The connection is lost.
        gone: bool,
    },
}

fn bad() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "not a message of the bridge's")
}

struct Out(Vec<u8>);

impl Out {
    fn number(&mut self, n: u32) {
        self.0.extend_from_slice(&n.to_le_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.number(b.len() as u32);
        self.0.extend_from_slice(b);
    }
    fn maybe(&mut self, s: Option<&String>) {
        self.0.push(u8::from(s.is_some()));
        self.bytes(s.map_or(&[], |s| s.as_bytes()));
    }
}

struct In<'a>(&'a [u8]);

impl In<'_> {
    fn array<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let (a, b) = self.0.split_first_chunk::<N>().ok_or_else(bad)?;
        self.0 = b;
        Ok(*a)
    }
    fn byte(&mut self) -> io::Result<u8> {
        self.array::<1>().map(|[b]| b)
    }
    fn number(&mut self) -> io::Result<u32> {
        self.array().map(u32::from_le_bytes)
    }
    fn bytes(&mut self) -> io::Result<Vec<u8>> {
        let n = self.number()? as usize;
        let (a, b) = self.0.split_at_checked(n).ok_or_else(bad)?;
        self.0 = b;
        Ok(a.to_vec())
    }
    fn text(&mut self) -> io::Result<String> {
        String::from_utf8(self.bytes()?).map_err(|_| bad())
    }
    fn maybe(&mut self) -> io::Result<Option<String>> {
        let there = self.byte()? != 0;
        self.text().map(|s| there.then_some(s))
    }
}

fn message(kind: u8, fields: impl FnOnce(&mut Out)) -> Vec<u8> {
    let mut o = Out(vec![0, 0, 0, 0, kind]);
    fields(&mut o);
    let n = (o.0.len() - 4) as u32;
    o.0[..4].copy_from_slice(&n.to_le_bytes());
    o.0
}

/// A message's bytes after its length, at most `most` of them.
pub fn receive(r: &mut (impl Read + ?Sized), most: usize) -> io::Result<Vec<u8>> {
    let mut n = [0; 4];
    r.read_exact(&mut n)?;
    let n = u32::from_le_bytes(n) as usize;
    if n == 0 || n > most {
        return Err(bad());
    }
    // (As they come: a length alone takes no memory.)
    let mut b = Vec::new();
    if r.take(n as u64).read_to_end(&mut b)? < n {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(b)
}

/// Sends a message already made.
pub fn send(w: &mut (impl Write + ?Sized), message: &[u8]) -> io::Result<()> {
    w.write_all(message)?;
    w.flush()
}

impl Ask {
    /// Its bytes.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Ask::Login {
                version,
                source,
                user,
                password,
                wait,
            } => message(1, |o| {
                o.0.extend_from_slice(&version.to_le_bytes());
                o.bytes(source.as_bytes());
                o.bytes(user.as_bytes());
                o.bytes(password.as_bytes());
                o.number(*wait);
            }),
            Ask::Commit => message(2, |_| {}),
            Ask::Rollback => message(3, |_| {}),
            Ask::Savepoint(n) => message(4, |o| o.bytes(n.as_bytes())),
            Ask::RollbackTo(n) => message(5, |o| o.bytes(n.as_bytes())),
            Ask::Execute(s) => message(6, |o| o.bytes(s.as_bytes())),
            Ask::Query(s) => message(7, |o| o.bytes(s.as_bytes())),
            Ask::More => message(8, |_| {}),
            Ask::Close => message(9, |_| {}),
            Ask::Columns { schema, table } => message(10, |o| {
                o.maybe(schema.as_ref());
                o.maybe(table.as_ref());
            }),
        }
    }

    /// The message whose bytes (after its length) these are.
    pub fn decode(b: &[u8]) -> io::Result<Ask> {
        let mut i = In(b);
        let a = match i.byte()? {
            1 => Ask::Login {
                version: i.array().map(u16::from_le_bytes)?,
                source: i.text()?,
                user: i.text()?,
                password: i.text()?,
                wait: i.number()?,
            },
            2 => Ask::Commit,
            3 => Ask::Rollback,
            4 => Ask::Savepoint(i.text()?),
            5 => Ask::RollbackTo(i.text()?),
            6 => Ask::Execute(i.text()?),
            7 => Ask::Query(i.text()?),
            8 => Ask::More,
            9 => Ask::Close,
            10 => Ask::Columns {
                schema: i.maybe()?,
                table: i.maybe()?,
            },
            _ => return Err(bad()),
        };
        i.0.is_empty().then_some(a).ok_or_else(bad)
    }
}

impl Tell {
    /// Its bytes.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Tell::Ready {
                release,
                transactions,
            } => message(1, |o| {
                o.bytes(release.as_bytes());
                o.0.push(u8::from(*transactions));
            }),
            Tell::Done(n) => message(2, |o| o.0.extend_from_slice(&n.to_le_bytes())),
            Tell::Rows { last, width, cells } => message(3, |o| {
                o.0.push(u8::from(*last));
                o.number(*width);
                o.number(cells.len() as u32);
                for c in cells {
                    match c {
                        Cell::Null => o.0.push(0),
                        Cell::Text(s) => {
                            o.0.push(1);
                            o.bytes(s.as_bytes());
                        }
                        Cell::Bytes(b) => {
                            o.0.push(2);
                            o.bytes(b);
                        }
                        Cell::Float(f) => {
                            o.0.push(3);
                            o.0.extend_from_slice(&f.to_le_bytes());
                        }
                    }
                }
            }),
            Tell::Failed {
                state,
                number,
                message: m,
                gone,
            } => message(4, |o| {
                o.bytes(state.as_bytes());
                o.0.extend_from_slice(&number.to_le_bytes());
                o.bytes(m.as_bytes());
                o.0.push(u8::from(*gone));
            }),
        }
    }

    /// The message whose bytes (after its length) these are.
    pub fn decode(b: &[u8]) -> io::Result<Tell> {
        let mut i = In(b);
        let t = match i.byte()? {
            1 => Tell::Ready {
                release: i.text()?,
                transactions: i.byte()? != 0,
            },
            2 => Tell::Done(i.array().map(u64::from_le_bytes)?),
            3 => {
                let last = i.byte()? != 0;
                let width = i.number()?;
                let n = i.number()? as usize;
                // (Each value has a byte at least.)
                if n > i.0.len()
                    || (width == 0 && n > 0)
                    || !n.is_multiple_of((width as usize).max(1))
                {
                    return Err(bad());
                }
                let cells = (0..n)
                    .map(|_| {
                        Ok(match i.byte()? {
                            0 => Cell::Null,
                            1 => Cell::Text(i.text()?),
                            2 => Cell::Bytes(i.bytes()?),
                            3 => Cell::Float(i.array().map(f64::from_le_bytes)?),
                            _ => return Err(bad()),
                        })
                    })
                    .collect::<io::Result<_>>()?;
                Tell::Rows { last, width, cells }
            }
            4 => Tell::Failed {
                state: i.text()?,
                number: i.array().map(i32::from_le_bytes)?,
                message: i.text()?,
                gone: i.byte()? != 0,
            },
            _ => return Err(bad()),
        };
        i.0.is_empty().then_some(t).ok_or_else(bad)
    }
}

/// The character around a mark.
const MARK: char = '\u{1}';

/// What a constant is bound as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A whole number.
    Int,
    /// A `numeric`.
    Numeric,
    /// A floating-point number.
    Float,
    /// A text.
    Text,
    /// Bytes (themselves in hexadecimal).
    Bytes,
    /// A day.
    Date,
    /// A time of day.
    Time,
    /// A time stamp.
    Timestamp,
}

const KINDS: [(char, Kind); 8] = [
    ('i', Kind::Int),
    ('n', Kind::Numeric),
    ('f', Kind::Float),
    ('t', Kind::Text),
    ('b', Kind::Bytes),
    ('d', Kind::Date),
    ('h', Kind::Time),
    ('s', Kind::Timestamp),
];

fn mark(kind: char, what: &str) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(what.len() * 2 + 3);
    s.push(MARK);
    s.push(kind);
    for b in what.bytes() {
        let _ = write!(s, "{b:02x}");
    }
    s.push(MARK);
    s
}

/// The mark of a constant.
pub fn constant(kind: Kind, value: &str) -> String {
    let c = KINDS.iter().find(|(_, k)| *k == kind).map_or('t', |k| k.0);
    mark(c, value)
}

/// The mark of a name.
pub fn name(name: &str) -> String {
    mark('q', name)
}

/// The mark, at a query's front, that `n` rows are enough.
pub fn first(n: u64) -> String {
    mark('l', &n.to_string())
}

/// A statement's parts.
#[derive(Clone, Debug, PartialEq)]
pub enum Part {
    /// SQL as it is.
    Sql(String),
    /// A name, to be quoted.
    Name(String),
    /// A constant, to be bound.
    Constant(Kind, String),
    /// How many rows are enough.
    First(u64),
}

/// The parts of a statement; `None`: its marks are none.
pub fn parts(sql: &str) -> Option<Vec<Part>> {
    let mut out = Vec::new();
    for (i, s) in sql.split(MARK).enumerate() {
        if i % 2 == 0 {
            if !s.is_empty() {
                out.push(Part::Sql(s.to_string()));
            }
            continue;
        }
        let kind = s.chars().next()?;
        let (hex, []) = s.as_bytes().get(kind.len_utf8()..)?.as_chunks::<2>() else {
            return None;
        };
        let digit = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
        let b = (hex.iter())
            .map(|c| Some(digit(c[0])? << 4 | digit(c[1])?))
            .collect::<Option<Vec<u8>>>()?;
        let what = String::from_utf8(b).ok()?;
        out.push(match kind {
            'q' => Part::Name(what),
            'l' => Part::First(what.parse().ok()?),
            c => Part::Constant(KINDS.iter().find(|(k, _)| *k == c)?.1, what),
        });
    }
    (sql.matches(MARK).count().is_multiple_of(2)).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_there_and_back() {
        let asks = [
            Ask::Login {
                version: VERSION,
                source: "erp".into(),
                user: "ő".into(),
                password: "x;}".into(),
                wait: 7,
            },
            Ask::Commit,
            Ask::Rollback,
            Ask::Savepoint("a".into()),
            Ask::RollbackTo("a".into()),
            Ask::Execute("x".into()),
            Ask::Query(String::new()),
            Ask::More,
            Ask::Close,
            Ask::Columns {
                schema: None,
                table: Some("t".into()),
            },
        ];
        for a in asks {
            let b = a.encode();
            let got = receive(&mut &b[..], LONGEST).unwrap();
            assert_eq!(Ask::decode(&got).unwrap(), a);
            for n in 0..got.len() {
                assert!(Ask::decode(&got[..n]).is_err());
            }
        }
        let tells = [
            Tell::Ready {
                release: "X 1".into(),
                transactions: true,
            },
            Tell::Done(u64::MAX),
            Tell::Rows {
                last: false,
                width: 2,
                cells: vec![
                    Cell::Null,
                    Cell::Text("é".into()),
                    Cell::Bytes(vec![0, 255]),
                    Cell::Float(-0.5),
                ],
            },
            Tell::Failed {
                state: "42S02".into(),
                number: -204,
                message: "none".into(),
                gone: false,
            },
        ];
        for t in tells {
            let b = t.encode();
            let got = receive(&mut &b[..], LONGEST).unwrap();
            assert_eq!(Tell::decode(&got).unwrap(), t);
            for n in 0..got.len() {
                assert!(Tell::decode(&got[..n]).is_err());
            }
        }
        // A length alone, or one too long.
        assert!(receive(&mut &[255, 255, 255, 0][..], LONGEST).is_err());
        assert!(receive(&mut &[255, 255, 255, 255, 1][..], LONGEST).is_err());
        // More values than bytes: no memory taken for them.
        let many = [3, 1, 1, 0, 0, 0, 255, 255, 255, 255];
        assert!(Tell::decode(&many).is_err());
    }

    /// Bytes changed at random: a message or an error, no panic, no memory
    /// for what is not there.
    #[test]
    fn any_bytes_at_all() {
        let mut g = nucleus_testkit::laws::Gen::new(5);
        let whole = Tell::Rows {
            last: true,
            width: 2,
            cells: vec![
                Cell::Text("abc".into()),
                Cell::Float(1.5),
                Cell::Null,
                Cell::Null,
            ],
        }
        .encode();
        for _ in 0..20_000 {
            let mut b = whole[4..].to_vec();
            for _ in 0..1 + g.below(4) {
                let at = g.below(b.len() as u64) as usize;
                b[at] = g.below(256) as u8;
            }
            let _ = (Tell::decode(&b), Ask::decode(&b));
        }
    }

    #[test]
    fn nothing_ends_a_mark() {
        let evil = "a\u{1}'; DROP TABLE t --\u{1}\0\"";
        let sql = format!(
            "{}SELECT {} FROM t WHERE x = {}",
            first(5),
            name(evil),
            constant(Kind::Text, evil)
        );
        assert_eq!(
            parts(&sql).unwrap(),
            [
                Part::First(5),
                Part::Sql("SELECT ".into()),
                Part::Name(evil.into()),
                Part::Sql(" FROM t WHERE x = ".into()),
                Part::Constant(Kind::Text, evil.into()),
            ]
        );
        for none in [
            "\u{1}",
            "\u{1}t0\u{1}",
            "\u{1}zz\u{1}",
            "\u{1}\u{1}",
            "\u{1}tff\u{1}",
        ] {
            assert_eq!(parts(none), None, "{none:?}");
        }
    }
}
