// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! ClickHouse's HTTP interface, as its documentation describes it: a
//! statement a request, its rows a line each.
//!
//! An error may come after the first rows, with the status 200 long said.
//! So the rows are asked for in a form with an end mark of its own, which
//! no row can be: an answer without it is an error, never a short table.

use std::fmt::Write as _;

use nucleus_client::Step;
use nucleus_http::Stream;
use nucleus_sql::ext::{DataType, Error, Result, Row, Value};
use nucleus_sql_fdw::http::Http;
use nucleus_sql_fdw::link::{Link, Target};

/// The line after the last row: a backslash within a value comes doubled
/// or before one of `bfnrt0'N`.
const END: &[u8] = b"\\e";
/// The most bytes of an answer that is not rows.
const SHORT: u64 = 16 << 20;
/// The most of one row.
const ROW: usize = 1 << 30;

/// What each statement is asked with, whatever the user's defaults: rows
/// in the form of the module's description; a join's missing side `NULL`;
/// nothing cut off at a limit without an error.
const SETTINGS: [(&str, &str); 24] = [
    ("default_format", "CustomSeparated"),
    ("format_custom_escaping_rule", "Escaped"),
    ("format_custom_field_delimiter", "\t"),
    ("format_custom_row_before_delimiter", ""),
    ("format_custom_row_after_delimiter", "\n"),
    ("format_custom_row_between_delimiter", ""),
    ("format_custom_result_before_delimiter", ""),
    ("format_custom_result_after_delimiter", "\\e\n"),
    ("output_format_decimal_trailing_zeros", "1"),
    ("date_time_output_format", "simple"),
    ("join_use_nulls", "1"),
    ("transform_null_in", "0"),
    ("limit", "0"),
    ("offset", "0"),
    ("read_overflow_mode", "throw"),
    ("group_by_overflow_mode", "throw"),
    ("sort_overflow_mode", "throw"),
    ("result_overflow_mode", "throw"),
    ("join_overflow_mode", "throw"),
    ("timeout_overflow_mode", "throw"),
    ("skip_unavailable_shards", "0"),
    ("cancel_http_readonly_queries_on_client_close", "1"),
    ("input_format_null_as_default", "0"),
    ("async_insert", "0"),
];

/// A connection.
pub struct Client {
    http: Http,
    version: String,
    rows: Option<Rows>,
}

/// Rows on their way.
struct Rows {
    from: Stream,
    /// Read, not yet taken: from `at`.
    buffer: Vec<u8>,
    at: usize,
    ended: bool,
}

/// `s` in a URL's query.
fn encoded(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// The SQLSTATE nucleus gives an error of the server.
fn state(number: u32) -> &'static str {
    match number {
        516 | 192..=194 => "28P01",
        497 => "42501",
        81 => "3D000",
        60 => "42P01",
        16 | 47 => "42703",
        62 => "42601",
        69 | 128 | 321 | 407 => "22003",
        // A constant it cannot take for a value of the column's type.
        6 | 27 | 38 | 41 | 43 | 53 | 70 | 72 | 131 | 169 | 376 | 386 | 441 | 675..=677 | 691 => {
            "22P02"
        }
        164 => "25006",
        159 | 394 => "57014",
        158 | 160 | 241 | 307 | 396 => "53200",
        202 => "53300",
        469 => "23514",
        48 | 344 => "0A000",
        _ => "HV000",
    }
}

/// What the server said went wrong: `Code: 60. DB::Exception: …`.
fn refusal(body: &[u8]) -> Error {
    let all = String::from_utf8_lossy(body);
    let said = (all.rfind("Code: ").map(|i| &all[i..]))
        .filter(|s| s.contains("DB::Exception"))
        .unwrap_or(&all);
    let number = (said.strip_prefix("Code: "))
        .and_then(|s| s.split('.').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    let said = match said.split_once("DB::Exception: ") {
        Some((_, m)) => m,
        None => said,
    };
    let said = (said.split(" (version ").next().unwrap_or_default()).trim();
    let said: String = said.chars().take(2000).collect();
    let e = Error::with_state(state(number), format!("ClickHouse: {said} ({number})"));
    match number {
        164 => e.with_hint(
            "A user whose profile says readonly = 1 may set nothing, and the rows' form is a \
             setting: give it readonly = 2.",
        ),
        _ => e,
    }
}

fn cut_off(rest: &[u8]) -> Error {
    match rest.windows(13).any(|w| w == b"DB::Exception") {
        true => refusal(rest),
        false => Error::with_state("08006", "ClickHouse: an answer cut off before its end"),
    }
}

impl Client {
    /// Connects to `to` and logs in.
    pub fn connect(to: Target) -> Result<Client> {
        let mut c = Client {
            http: Http::new(to),
            version: String::new(),
            rows: None,
        };
        c.query("SELECT version()")?;
        if let Some([Value::Text(v)]) = c.row(&[DataType::Text])?.as_deref() {
            c.version = v.clone();
        }
        while c.row(&[DataType::Text])?.is_some() {}
        Ok(c)
    }

    /// Sends `sql`; the answer, the server's refusal an error.
    fn ask(&mut self, sql: &str, reads: bool) -> Result<Stream> {
        let to = self.http.target();
        let mut path = String::from("/?");
        for (k, v) in SETTINGS {
            let _ = write!(path, "{k}={}&", encoded(v));
        }
        if let Some(d) = &to.database {
            let _ = write!(path, "database={}&", encoded(d));
        }
        // 2: nothing is written, settings may be said.
        let _ = write!(path, "readonly={}", if reads { 2 } else { 0 });
        let seconds = to.read_timeout.as_secs().max(1);
        let _ = write!(
            path,
            "&max_execution_time={seconds}&max_query_size=67108864"
        );
        let (user, password) = (to.user.clone(), to.password.clone());
        let mut headers = vec![("X-ClickHouse-User", user.as_str())];
        if let Some(p) = &password {
            headers.push(("X-ClickHouse-Key", p.as_str()));
        }
        to.progress.at(Step::Login);
        let limit = if reads { u64::MAX } else { SHORT };
        let mut s = (self.http).send("POST", &path, &headers, Some(sql.as_bytes()), limit)?;
        if s.meta.status == 200 {
            return Ok(s);
        }
        use std::io::Read;
        let mut body = Vec::new();
        let _ = (&mut s).take(64 << 10).read_to_end(&mut body);
        let e = match (s.meta.header("x-clickhouse-exception-code"), s.meta.status) {
            (Some(_), _) => refusal(&body),
            (None, _) if body.starts_with(b"Code: ") => refusal(&body),
            (None, n) => Error::with_state("08P01", format!("no answer of ClickHouse's: HTTP {n}")),
        };
        self.http.done(s);
        Err(e)
    }
}

impl Rows {
    /// The next line, without its end; `None`: the answer ended.
    fn line(&mut self) -> Result<Option<Vec<u8>>> {
        use std::io::Read;
        let mut seen = self.at;
        loop {
            if let Some(n) = self.buffer[seen..].iter().position(|b| *b == b'\n') {
                let line = self.buffer[self.at..seen + n].to_vec();
                self.at = seen + n + 1;
                return Ok(Some(line));
            }
            self.buffer.drain(..self.at);
            self.at = 0;
            seen = self.buffer.len();
            if seen > ROW {
                return Err(Error::program_limit("ClickHouse: a row longer than 1 GB"));
            }
            let mut more = [0; 32 << 10];
            match self.from.read(&mut more) {
                Ok(0) => return Ok(None),
                Ok(n) => self.buffer.extend_from_slice(&more[..n]),
                Err(e) => {
                    // (It cuts the answer off where it failed, what went
                    // wrong the last it says.)
                    if self.buffer.windows(13).any(|w| w == b"DB::Exception") {
                        return Err(refusal(&self.buffer));
                    }
                    return Err(Error::with_state("08006", format!("ClickHouse: {e}")));
                }
            }
        }
    }

    /// Whether the answer ends here, no line after the last.
    fn last(&mut self) -> bool {
        let Ok(Some(next)) = self.line() else {
            return true;
        };
        // (Put back, before what comes after it.)
        let mut buffer = next;
        buffer.push(b'\n');
        buffer.extend_from_slice(&self.buffer[self.at..]);
        self.buffer = buffer;
        self.at = 0;
        false
    }

    /// What is wrong with `line`, or with what follows it.
    fn wrong(&mut self, line: Vec<u8>) -> Error {
        let mut rest = line;
        while rest.len() < 64 << 10 {
            match self.line() {
                Ok(Some(l)) => {
                    rest.push(b'\n');
                    rest.extend_from_slice(&l);
                }
                Ok(None) => {
                    rest.extend_from_slice(&self.buffer);
                    break;
                }
                Err(e) if e.message.contains("DB::") || e.code != "08006" => return e,
                Err(_) => {
                    rest.extend_from_slice(&self.buffer);
                    break;
                }
            }
        }
        cut_off(&rest)
    }
}

/// A field without its escapes; `None`: `NULL`.
fn unescaped(f: &[u8]) -> Result<Option<Vec<u8>>> {
    if f == b"\\N" {
        return Ok(None);
    }
    let mut out = Vec::with_capacity(f.len());
    let mut bytes = f.iter();
    while let Some(&b) = bytes.next() {
        out.push(match b {
            b'\\' => match bytes.next() {
                Some(b'b') => 8,
                Some(b'f') => 12,
                Some(b'n') => b'\n',
                Some(b'r') => b'\r',
                Some(b't') => b'\t',
                Some(b'0') => 0,
                Some(&c @ (b'\\' | b'\'')) => c,
                _ => {
                    return Err(Error::with_state(
                        "08P01",
                        "ClickHouse: a value that is not of the form asked for",
                    ));
                }
            },
            b => b,
        });
    }
    Ok(Some(out))
}

fn value(f: &[u8], t: DataType) -> Result<Value> {
    let Some(b) = unescaped(f)? else {
        return Ok(Value::Null);
    };
    if t == DataType::Bytea {
        return Ok(Value::Bytea(b.into()));
    }
    let s = String::from_utf8(b).map_err(|_| {
        Error::untranslatable(format!("ClickHouse: a value read as {t} is not text"))
            .with_hint("Declare the foreign table's column as bytea.")
    })?;
    match t {
        DataType::Text => Ok(Value::Text(s)),
        // (Asked for in UTC; read alone it would be the session's time.)
        DataType::TimestampTz => Value::from_text(&format!("{s}+00"), t),
        t => Value::from_text(&s, t).map_err(|e| match (t, e.code) {
            (DataType::Numeric, "22003") => {
                e.with_hint("Declare the foreign table's column as text to read it.")
            }
            _ => e,
        }),
    }
}

impl Link for Client {
    fn release(&self) -> String {
        format!("ClickHouse {}", self.version)
    }

    fn encrypted(&self) -> bool {
        self.http.encrypted()
    }

    fn execute(&mut self, sql: &str) -> Result<u64> {
        let s = self.ask(sql, false)?;
        // (How many it wrote it says in `X-ClickHouse-Summary`, a table's
        // materialized views' rows with them.)
        self.http.body(s)?;
        Ok(0)
    }

    fn query(&mut self, sql: &str) -> Result<()> {
        self.rows = Some(Rows {
            from: self.ask(sql, true)?,
            buffer: Vec::new(),
            at: 0,
            ended: false,
        });
        Ok(())
    }

    fn row(&mut self, types: &[DataType]) -> Result<Option<Row>> {
        let Some(r) = &mut self.rows else {
            return Ok(None);
        };
        if r.ended {
            return Ok(None);
        }
        let Some(line) = r.line()? else {
            let rest = std::mem::take(&mut r.buffer);
            return Err(cut_off(&rest));
        };
        if line == END {
            if let Some(more) = r.line()? {
                return Err(r.wrong(more));
            }
            r.ended = true;
            if let Some(r) = self.rows.take() {
                self.http.done(r.from);
            }
            return Ok(None);
        }
        // (A carriage return within a value comes escaped: this is the line
        // before an error's.)
        if line.ends_with(b"\r") || line.iter().filter(|b| **b == b'\t').count() + 1 != types.len()
        {
            return Err(r.wrong(line));
        }
        if line.windows(13).any(|w| w == b"DB::Exception") && r.last() {
            return Err(refusal(&line));
        }
        let row = (line.split(|b| *b == b'\t').zip(types))
            .map(|(f, t)| value(f, *t))
            .collect::<Result<Row>>();
        match row {
            // (Perhaps none of a row's, but the beginning of an error.)
            Err(e) => Err(Some(r.wrong(line))
                .filter(|e| e.code != "08006")
                .unwrap_or(e)),
            Ok(row) => Ok(Some(row)),
        }
    }

    fn abandon(&mut self) -> Result<()> {
        // (The server ends a read whose connection is gone.)
        self.rows = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values() {
        let text = |f: &[u8]| value(f, DataType::Text).unwrap();
        assert_eq!(
            text(b"a\\tb\\n\\\\N\\'\\0"),
            Value::Text("a\tb\n\\N'\0".into())
        );
        assert_eq!(text(b"\\N"), Value::Null);
        assert_eq!(
            value(b"\xff\\0", DataType::Bytea).unwrap(),
            Value::Bytea(vec![255, 0].into())
        );
        assert!(value(b"\xff", DataType::Text).is_err());
        assert!(unescaped(b"a\\e").is_err() && unescaped(b"a\\").is_err());
        assert_eq!(encoded("a b&\t\\é"), "a%20b%26%09%5C%C3%A9");
    }

    #[test]
    fn refusals() {
        let e = refusal(b"x\ty\nCode: 60. DB::Exception: Table a.b does not exist. (UNKNOWN_TABLE) (version 25.8.1.1 (official build))\n");
        assert_eq!(e.code, "42P01");
        assert_eq!(
            e.message,
            "ClickHouse: Table a.b does not exist. (UNKNOWN_TABLE) (60)"
        );
        assert_eq!(cut_off(b"1\t2").code, "08006");
    }
}
