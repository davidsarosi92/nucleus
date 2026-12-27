// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! One connection to a source, in a process of its own: what a driver does
//! to its process, it does to this one alone.  It is told where to connect
//! on its standard input, and answers on its standard output.

use std::io::{self, Read, Write};

use nucleus_odbc_fdw::wire::{self, Ask, Cell, Kind, Part, Tell};

use crate::odbc::{self, Connection, Constant, Failure};

/// Rows of an answer: as many, or as many bytes.
const ROWS: usize = 1000;
const BYTES: usize = 256 << 10;

/// The first message: the driver manager's library (or none), the
/// connection string, how long it may take (seconds).
pub fn first(manager: Option<&str>, string: &str, wait: u32) -> Vec<u8> {
    // (An `Ask` of its own: no other message has a string so.)
    Ask::Login {
        version: wire::VERSION,
        source: manager.unwrap_or("").to_string(),
        user: String::new(),
        password: string.to_string(),
        wait,
    }
    .encode()
}

struct Worker {
    c: Connection,
    quote: String,
    transactions: bool,
}

fn failed(f: Failure, gone: bool) -> Tell {
    Tell::Failed {
        gone: gone || f.state.starts_with("08"),
        state: f.state,
        number: f.number,
        message: f.message,
    }
}

/// `YYYY-MM-DD` and `hh:mm:ss[.f]` as numbers.
fn numbers(s: &str) -> Option<([i16; 6], u32)> {
    let mut out = [0; 6];
    let (s, fraction) = s.split_once('.').unwrap_or((s, ""));
    for (n, p) in s.split(['-', ':', ' ']).enumerate() {
        *out.get_mut(n)? = p.parse().ok()?;
    }
    let ns = match fraction {
        "" => 0,
        f if f.len() <= 9 && f.bytes().all(|b| b.is_ascii_digit()) => {
            format!("{f:0<9}").parse().ok()?
        }
        _ => return None,
    };
    Some((out, ns))
}

fn constant(kind: Kind, s: &str) -> Option<Constant> {
    Some(match kind {
        Kind::Int | Kind::Numeric => {
            if let (Kind::Int, Ok(n)) = (kind, s.parse()) {
                return Some(Constant::Int(n));
            }
            let digits = s.strip_prefix('-').unwrap_or(s);
            let (whole, after) = digits.split_once('.').unwrap_or((digits, ""));
            if whole.is_empty() || !(whole.bytes().chain(after.bytes())).all(|b| b.is_ascii_digit())
            {
                return None;
            }
            Constant::Decimal(s.into(), whole.len() + after.len(), after.len() as i16)
        }
        Kind::Float => Constant::Float(s.parse().ok()?),
        Kind::Text => Constant::Text(s.into()),
        Kind::Bytes => {
            let (b, []) = s.as_bytes().as_chunks::<2>() else {
                return None;
            };
            let digit = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
            Constant::Bytes(
                b.iter()
                    .map(|c| Some(digit(c[0])? << 4 | digit(c[1])?))
                    .collect::<Option<_>>()?,
            )
        }
        Kind::Date => {
            let ([y, m, d, ..], _) = numbers(s)?;
            Constant::Date(y, m as u16, d as u16)
        }
        Kind::Time => {
            let ([h, m, s, ..], 0) = numbers(s)? else {
                return None;
            };
            Constant::Time(h as u16, m as u16, s as u16)
        }
        Kind::Timestamp => {
            let (n, ns) = numbers(s)?;
            Constant::Timestamp(n, ns)
        }
    })
}

impl Worker {
    /// The statement as this system writes it, its constants apart, how
    /// many rows are wanted.
    fn said(&self, sql: &str) -> Result<(String, Vec<Constant>, Option<u64>), Failure> {
        let none = || Failure::own("HY000", "a statement with marks that are none");
        let (mut out, mut constants, mut most) = (String::new(), Vec::new(), None);
        for p in wire::parts(sql).ok_or_else(none)? {
            match p {
                Part::Sql(s) => out.push_str(&s),
                Part::Name(n) => {
                    let q = self.quote.as_str();
                    if q.is_empty() {
                        // (It quotes none: then only what needs none.)
                        let plain = n.starts_with(|c: char| c.is_ascii_alphabetic())
                            && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
                        if !plain {
                            return Err(Failure::own(
                                "42000",
                                format!("the source takes no name such as \"{n}\""),
                            ));
                        }
                        out.push_str(&n);
                    } else {
                        // (`[`, of some, ends in `]`.)
                        let end = if q == "[" { "]" } else { q };
                        out.push_str(q);
                        out.push_str(&n.replace(end, &end.repeat(2)));
                        out.push_str(end);
                    }
                }
                Part::Constant(k, v) => {
                    constants.push(constant(k, &v).ok_or_else(none)?);
                    out.push('?');
                }
                Part::First(n) => most = Some(n),
            }
        }
        Ok((out, constants, most))
    }

    fn rows(&mut self) -> Result<Tell, Failure> {
        let width = self.c.width() as u32;
        let (mut cells, mut bytes, mut last) = (Vec::new(), 0, false);
        while cells.len() < ROWS * width.max(1) as usize && bytes < BYTES {
            let Some(row) = self.c.fetch()? else {
                last = true;
                self.c.close()?;
                break;
            };
            for v in row {
                cells.push(match v {
                    odbc::Read::Null => Cell::Null,
                    odbc::Read::Text(s) => {
                        bytes += s.len();
                        Cell::Text(s)
                    }
                    odbc::Read::Bytes(b) => {
                        bytes += b.len();
                        Cell::Bytes(b)
                    }
                    odbc::Read::Float(f) => Cell::Float(f),
                });
            }
        }
        Ok(Tell::Rows { last, width, cells })
    }

    fn change(&self) -> Result<(), Failure> {
        self.transactions
            .then_some(())
            .ok_or_else(|| Failure::own("0A000", "the source has no transactions: it is only read"))
    }

    fn answer(&mut self, a: Ask) -> Result<Tell, Failure> {
        let done = Tell::Done(0);
        Ok(match a {
            Ask::Login { .. } => return Err(Failure::own("08P01", "logged in already")),
            Ask::Commit => {
                self.c.end(true)?;
                done
            }
            Ask::Rollback => {
                self.c.end(false)?;
                done
            }
            Ask::Savepoint(n) | Ask::RollbackTo(n)
                if !n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
            {
                return Err(Failure::own("3B001", "a savepoint's name that is none"));
            }
            Ask::Savepoint(n) => {
                // (No function of ODBC's: the standard's words, but for DB2,
                // which wants more of them, and SQL Server.)
                let of = self.c.says(17).to_ascii_lowercase();
                let sql = if of.starts_with("db2") {
                    format!("SAVEPOINT {n} ON ROLLBACK RETAIN CURSORS")
                } else if of.contains("microsoft sql server") {
                    format!("SAVE TRANSACTION {n}")
                } else {
                    format!("SAVEPOINT {n}")
                };
                self.c.run(&sql, &[], None)?;
                done
            }
            Ask::RollbackTo(n) => {
                let of = self.c.says(17).to_ascii_lowercase();
                let sql = if of.contains("microsoft sql server") {
                    format!("ROLLBACK TRANSACTION {n}")
                } else {
                    format!("ROLLBACK TO SAVEPOINT {n}")
                };
                self.c.run(&sql, &[], None)?;
                done
            }
            Ask::Execute(sql) => {
                self.change()?;
                let (sql, constants, _) = self.said(&sql)?;
                let n = self.c.run(&sql, &constants, None)?;
                self.c.close()?;
                Tell::Done(n)
            }
            Ask::Query(sql) => {
                let (sql, constants, most) = self.said(&sql)?;
                self.c.run(&sql, &constants, most)?;
                if self.c.width() == 0 {
                    return Err(Failure::own("HY000", "the query gives no rows"));
                }
                self.rows()?
            }
            Ask::More => self.rows()?,
            Ask::Close => {
                self.c.close()?;
                done
            }
            Ask::Columns { schema, table } => {
                self.c.columns(schema.as_deref(), table.as_deref())?;
                // TABLE_NAME, COLUMN_NAME, DATA_TYPE, NULLABLE: the third,
                // the fourth, the fifth and the eleventh.
                let mut cells = Vec::new();
                while let Some(mut r) = self.c.fetch()? {
                    if r.len() < 11 {
                        return Err(Failure::own("HY000", "SQLColumns gives too few columns"));
                    }
                    for i in [2, 3, 4, 10] {
                        cells.push(match std::mem::replace(&mut r[i], odbc::Read::Null) {
                            odbc::Read::Text(s) if i == 10 => {
                                Cell::Text(if s == "0" { "NO" } else { "YES" }.into())
                            }
                            odbc::Read::Text(s) => Cell::Text(s),
                            _ => Cell::Text(String::new()),
                        });
                    }
                }
                self.c.close()?;
                Tell::Rows {
                    last: true,
                    width: 4,
                    cells,
                }
            }
        })
    }
}

/// The process: until its input ends.
pub fn run() -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut next = |most| -> io::Result<Option<Ask>> {
        match wire::receive(&mut input as &mut dyn Read, most) {
            Ok(b) => Ask::decode(&b).map(Some),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
            Err(e) => Err(e),
        }
    };
    let mut tell = |t: Tell| wire::send(&mut output as &mut dyn Write, &t.encode());
    let Some(Ask::Login {
        source,
        password: string,
        wait,
        ..
    }) = next(wire::LONGEST)?
    else {
        return Ok(());
    };
    let manager = (!source.is_empty()).then_some(source.as_str());
    let opened = Connection::open(manager, &string, wait).and_then(|c| {
        let release = format!("{} {}", c.says(17), c.says(18));
        let quote = c.says(29).trim().to_string();
        let transactions = c.transactions()?;
        Ok((
            Worker {
                c,
                quote,
                transactions,
            },
            release,
        ))
    });
    let (mut w, release) = match opened {
        Ok(o) => o,
        Err(f) => return tell(failed(f, true)),
    };
    tell(Tell::Ready {
        release,
        transactions: w.transactions,
    })?;
    while let Some(a) = next(wire::LONGEST)? {
        tell(w.answer(a).unwrap_or_else(|f| failed(f, false)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_as_they_are_bound() {
        use Constant as C;
        for (k, s, want) in [
            (Kind::Int, "-7", Some(C::Int(-7))),
            (
                Kind::Int,
                "3000000000",
                Some(C::Decimal("3000000000".into(), 10, 0)),
            ),
            (
                Kind::Numeric,
                "-12.50",
                Some(C::Decimal("-12.50".into(), 4, 2)),
            ),
            (Kind::Numeric, "NaN", None),
            (Kind::Bytes, "00ff", Some(C::Bytes(vec![0, 255]))),
            (Kind::Bytes, "0", None),
            (Kind::Date, "2026-12-27", Some(C::Date(2026, 12, 27))),
            (Kind::Time, "23:59:01", Some(C::Time(23, 59, 1))),
            (Kind::Time, "23:59:01.5", None),
            (
                Kind::Timestamp,
                "2026-12-27 01:02:03.25",
                Some(C::Timestamp([2026, 12, 27, 1, 2, 3], 250_000_000)),
            ),
            (Kind::Timestamp, "2026-12-27 01:02:03:04", None),
        ] {
            assert_eq!(constant(k, s), want, "{s}");
        }
    }
}
