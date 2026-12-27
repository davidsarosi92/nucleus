// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A connection to the bridge, and through it to a source.

use std::collections::VecDeque;
use std::io::{Read, Write};

use nucleus_client::Step;
use nucleus_sql::ext::{DataType, Error, Result, Row, Value};
use nucleus_sql_fdw::link::{Encrypt, Link, Target};

use crate::wire::{self, Ask, Cell, Tell};

trait Both: Read + Write + Send {}
impl<T: Read + Write + Send> Both for T {}

/// A connection.
pub struct Client {
    stream: Box<dyn Both>,
    release: String,
    encrypted: bool,
    transactions: bool,
    /// Rows come, not yet taken; whether more do.
    rows: VecDeque<Cell>,
    width: usize,
    more: bool,
    lost: Option<Error>,
    whom: String,
}

/// The SQLSTATE nucleus has for ODBC's `state` (and the systems' numbers
/// where a driver says only that something failed).
fn state(state: &str, number: i32, release: &str) -> &'static str {
    let oracle = release.starts_with("Oracle");
    match (state, number) {
        (_, 1) if oracle => "23505",
        (_, 1400 | 1407) if oracle => "23502",
        (_, 2290) if oracle => "23514",
        (_, 2291 | 2292) if oracle => "23503",
        (_, 8177 | 60) if oracle => "40001",
        (_, 942) if oracle => "42P01",
        (_, 904) if oracle => "42703",
        (_, 1031) if oracle => "42501",
        (_, 12899) if oracle => "22001",
        (_, 1438) if oracle => "22003",
        (_, 1017) if oracle => "28P01",
        (_, -803) => "23505",
        (_, -407) => "23502",
        (_, -545) => "23514",
        (_, -530 | -532) => "23503",
        (_, -911 | -913) => "40001",
        (_, -204) => "42P01",
        (_, -551) => "42501",
        ("23505", _) => "23505",
        ("23502", _) => "23502",
        ("23503", _) => "23503",
        ("23514" | "23513", _) => "23514",
        ("22001" | "01004", _) => "22001",
        ("22003", _) => "22003",
        ("22007" | "22008" | "22018", _) => "22P02",
        ("22021", _) => "22P05",
        ("28000", _) => "28P01",
        ("3D000", _) => "3D000",
        ("40001" | "40P01", _) => "40001",
        ("42S02", _) => "42P01",
        ("42S22", _) => "42703",
        ("42501", _) => "42501",
        ("42000" | "42601" | "37000", _) => "42601",
        ("0A000" | "HYC00" | "IM001", _) => "0A000",
        ("54000", _) => "54000",
        ("HYT00" | "HYT01", _) => "57014",
        ("08P01", _) => "08P01",
        (s, _) if s.starts_with("08") => "08006",
        (s, _) if s.starts_with("23") => "23000",
        _ => "HV000",
    }
}

fn malformed() -> Error {
    Error::with_state("08P01", "an answer that is not the ODBC bridge's")
}

impl Client {
    /// Connects to the bridge at `to`, and by it to the source `to` names
    /// as its database.
    pub fn connect(to: &Target) -> Result<Client> {
        let source = to.database.clone().ok_or_else(|| {
            Error::invalid_parameter("option dbname is required: the bridge's name for the source")
        })?;
        let tcp = to.tcp()?;
        let waits = tcp.try_clone().map_err(|e| to.failed(&e))?;
        let (stream, encrypted): (Box<dyn Both>, bool) = match &to.encrypt {
            Encrypt::Must(tls) => (Box::new(to.encrypted(tcp, &**tls)?.stream), true),
            _ if nucleus_client::is_loopback(&to.host) => (Box::new(tcp), false),
            _ => {
                return Err(Error::invalid_parameter(
                    "the bridge takes an encrypted link alone from another machine",
                ));
            }
        };
        let mut c = Client {
            stream,
            release: String::new(),
            encrypted,
            transactions: false,
            rows: VecDeque::new(),
            width: 0,
            more: false,
            lost: None,
            whom: format!("{}:{}", to.host, to.port),
        };
        to.progress.at(Step::Protocol);
        waits
            .set_read_timeout(Some(to.read_timeout))
            .map_err(|e| to.failed(&e))?;
        let wait = u32::try_from(to.read_timeout.as_millis()).unwrap_or(u32::MAX);
        let said = c.ask(&Ask::Login {
            version: wire::VERSION,
            source,
            user: to.user.clone(),
            password: to.password.clone().unwrap_or_default(),
            wait,
        });
        // (The bridge answered: what it says is of the login.)
        if !matches!(&said, Err(e) if matches!(e.code, "08P01" | "08006")) {
            to.progress.at(Step::Login);
        }
        let Tell::Ready {
            release,
            transactions,
        } = said?
        else {
            return Err(malformed());
        };
        c.release = release;
        c.transactions = transactions;
        Ok(c)
    }

    fn ask(&mut self, a: &Ask) -> Result<Tell> {
        if let Some(e) = &self.lost {
            return Err(e.clone());
        }
        let sent = wire::send(&mut *self.stream, &a.encode());
        let got = sent.and_then(|()| wire::receive(&mut *self.stream, wire::LONGEST));
        match got.and_then(|b| Tell::decode(&b)) {
            Ok(Tell::Failed {
                state: s,
                number,
                message,
                gone,
            }) => {
                let message = match number {
                    0 => format!("ODBC: {message} [{s}]"),
                    n => format!("ODBC: {message} [{s}, {n}]"),
                };
                let e = Error::with_state(state(&s, number, &self.release), message);
                if gone {
                    self.lost = Some(e.clone());
                }
                Err(e)
            }
            Ok(t) => Ok(t),
            Err(e) => {
                let e = match e.kind() {
                    std::io::ErrorKind::InvalidData => malformed(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
                        Error::with_state("08006", format!("{}: no answer in time", self.whom))
                    }
                    std::io::ErrorKind::UnexpectedEof => Error::with_state(
                        "08006",
                        format!("{}: the ODBC bridge hung up", self.whom),
                    ),
                    _ => Error::with_state("08006", format!("{}: {e}", self.whom)),
                };
                self.lost = Some(e.clone());
                Err(e)
            }
        }
    }

    fn done(&mut self, a: &Ask) -> Result<u64> {
        match self.ask(a)? {
            Tell::Done(n) => Ok(n),
            _ => Err(self.astray()),
        }
    }

    /// An answer that is not one to what was asked: nothing more is asked.
    fn astray(&mut self) -> Error {
        self.lost = Some(malformed());
        malformed()
    }

    fn come(&mut self, a: &Ask) -> Result<()> {
        match self.ask(a)? {
            // (None, and more to come: that could go on for ever.)
            Tell::Rows { last, width, cells } if last || !cells.is_empty() => {
                self.rows = cells.into();
                self.width = width as usize;
                self.more = !last;
                Ok(())
            }
            _ => Err(self.astray()),
        }
    }
}

/// `c` as a value of `t`.
fn value(c: Cell, t: DataType) -> Result<Value> {
    Ok(match c {
        Cell::Null => Value::Null,
        Cell::Float(f) if t == DataType::Text => Value::Text(Value::Float(f).render()),
        Cell::Float(f) => Value::Float(f).cast(t)?,
        Cell::Bytes(b) if t == DataType::Bytea => Value::Bytea(b.into()),
        Cell::Bytes(b) => {
            let s = String::from_utf8(b).map_err(|_| {
                Error::untranslatable(format!("bytes that are no text, read as {t}"))
                    .with_hint("Declare the column bytea.")
            })?;
            Value::from_text(&s, t)?
        }
        Cell::Text(s) if t == DataType::Text => Value::Text(s),
        Cell::Text(s) if t == DataType::Bytea => Value::Bytea(s.into_bytes().into()),
        // (Oracle's DATE has a time: midnight, of a day alone.)
        Cell::Text(s) if t == DataType::Date => match Value::from_text(&s, DataType::Timestamp) {
            Ok(v) if s.len() > 10 => {
                let day = v.clone().cast(t)?;
                if day.clone().cast(DataType::Timestamp)? != v {
                    return Err(Error::invalid_text(format!("\"{s}\" is not a day alone"))
                        .with_hint("Declare the column timestamp."));
                }
                day
            }
            _ => Value::from_text(&s, t)?,
        },
        // (Some give 1.000 for a whole number, and .5 for a half.)
        Cell::Text(s) if t.is_integer() => {
            Value::from_text(s.trim(), DataType::Numeric)?.cast(t)?
        }
        Cell::Text(s) => Value::from_text(s.trim(), t)?,
    })
}

impl Link for Client {
    fn release(&self) -> String {
        self.release.clone()
    }

    fn encrypted(&self) -> bool {
        self.encrypted
    }

    fn commit(&mut self) -> Result<()> {
        self.done(&Ask::Commit).map(|_| ())
    }

    fn rollback(&mut self) -> Result<()> {
        self.done(&Ask::Rollback).map(|_| ())
    }

    fn savepoint(&mut self, name: &str) -> Result<()> {
        if !self.transactions {
            // (Nothing is written there, so nothing is to be undone.)
            return Ok(());
        }
        self.done(&Ask::Savepoint(name.into())).map(|_| ())
    }

    fn rollback_to(&mut self, name: &str) -> Result<()> {
        if !self.transactions {
            return Ok(());
        }
        self.done(&Ask::RollbackTo(name.into())).map(|_| ())
    }

    fn release_savepoint(&mut self, _: &str) -> Result<()> {
        // (Not every system has the statement; the transaction's end is
        // theirs too.)
        Ok(())
    }

    fn execute(&mut self, sql: &str) -> Result<u64> {
        self.done(&Ask::Execute(sql.into()))
    }

    fn query(&mut self, sql: &str) -> Result<()> {
        match sql.strip_prefix(crate::sql::COLUMNS) {
            Some(of) => {
                let mut names = of.split('\0').map(|n| {
                    let n = n.strip_prefix('=')?;
                    Some(n.to_string())
                });
                let mut next = || names.next().flatten();
                let (schema, table) = (next(), next());
                self.come(&Ask::Columns { schema, table })
            }
            None => self.come(&Ask::Query(sql.into())),
        }
    }

    fn row(&mut self, types: &[DataType]) -> Result<Option<Row>> {
        while self.rows.is_empty() {
            if !self.more {
                return Ok(None);
            }
            self.come(&Ask::More)?;
        }
        if self.width != types.len() || self.rows.len() < self.width {
            return Err(malformed());
        }
        (self.rows.drain(..self.width).zip(types))
            .map(|(c, t)| value(c, *t))
            .collect::<Result<_>>()
            .map(Some)
    }

    fn abandon(&mut self) -> Result<()> {
        self.rows.clear();
        if let Some(e) = &self.lost {
            return Err(e.clone());
        }
        if std::mem::take(&mut self.more) {
            self.done(&Ask::Close)?;
        }
        Ok(())
    }
}
