// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! Trino's client protocol, as its documentation describes it: a
//! statement is posted, and its answer read page by page, each naming the
//! next.  The next is asked of the server connected to, whatever host it
//! names: the login goes nowhere else.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use nucleus_client::Step;
use nucleus_sql::ext::{DataType, Error, Result, Row, Value};
use nucleus_sql_fdw::http::Http;
use nucleus_sql_fdw::link::{Link, Target};

use crate::json::Json;

/// The most bytes of one page.
const PAGE: u64 = 256 << 20;

/// A connection.
pub struct Client {
    http: Http,
    login: Option<String>,
    version: String,
    /// The columns' types there.
    columns: Vec<String>,
    /// The rows of the page read, each its JSON.
    rows: VecDeque<String>,
    /// Where the next page is.
    next: Option<String>,
    changed: u64,
}

/// `bytes` in base 64 (RFC 4648 §4).
fn base64(bytes: &[u8]) -> String {
    const OF: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = c.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - c.len()));
        for i in 0..4 {
            out.push(match i <= c.len() {
                true => OF[(n >> (18 - 6 * i)) as usize & 63] as char,
                false => '=',
            });
        }
    }
    out
}

/// The SQLSTATE nucleus gives an error of the server.
fn state(name: &str) -> &'static str {
    match name {
        "PERMISSION_DENIED" => "42501",
        "TABLE_NOT_FOUND" => "42P01",
        "SCHEMA_NOT_FOUND" => "3F000",
        "CATALOG_NOT_FOUND" => "3D000",
        "COLUMN_NOT_FOUND" => "42703",
        "SYNTAX_ERROR" => "42601",
        "NUMERIC_VALUE_OUT_OF_RANGE" => "22003",
        "INVALID_CAST_ARGUMENT" | "INVALID_LITERAL" | "TYPE_MISMATCH" => "22P02",
        "CONSTRAINT_VIOLATION" => "23502",
        "NOT_SUPPORTED" => "0A000",
        "TRANSACTION_CONFLICT" => "40001",
        "USER_CANCELED" | "ADMINISTRATIVELY_KILLED" => "57014",
        "EXCEEDED_TIME_LIMIT" => "57014",
        "SERVER_SHUTTING_DOWN" | "SERVER_STARTING_UP" => "57P03",
        "QUERY_QUEUE_FULL" => "53300",
        n if n.starts_with("EXCEEDED_") || n == "CLUSTER_OUT_OF_MEMORY" => "53200",
        _ => "HV000",
    }
}

fn malformed() -> Error {
    Error::with_state("08P01", "Trino: an answer that is not of its protocol")
}

/// The path of a page's URL.
fn path(url: &str) -> Result<String> {
    let rest = url.split_once("://").ok_or_else(malformed)?.1;
    let at = rest.find('/').ok_or_else(malformed)?;
    Ok(rest[at..].to_string())
}

impl Client {
    /// Connects to `to` and logs in.
    pub fn connect(to: Target) -> Result<Client> {
        // (Trino takes a password over an encrypted link alone.)
        let login = (to.password.as_ref())
            .map(|p| format!("Basic {}", base64(format!("{}:{p}", to.user).as_bytes())));
        let mut c = Client {
            http: Http::new(to),
            login,
            version: String::new(),
            columns: Vec::new(),
            rows: VecDeque::new(),
            next: None,
            changed: 0,
        };
        c.query("SELECT node_version FROM system.runtime.nodes WHERE coordinator")?;
        while let Some(r) = c.row(&[DataType::Text])? {
            if let [Value::Text(v)] = &r[..] {
                c.version = v.clone();
            }
        }
        Ok(c)
    }

    /// A request of the protocol: its answer's page.  One the server has
    /// no time for (`503` and its like) is asked again, as the protocol
    /// says, for as long as an answer may take.
    fn ask(&mut self, method: &str, path: &str, body: Option<&str>) -> Result<Vec<u8>> {
        let to = self.http.target();
        to.progress.at(Step::Login);
        let (user, catalog) = (to.user.clone(), to.database.clone());
        let waits = to.read_timeout;
        let mut headers = vec![
            ("X-Trino-User", user.as_str()),
            ("X-Trino-Source", "nucleus"),
            ("X-Trino-Time-Zone", "UTC"),
            // (Else time stamps come cut to milliseconds.)
            ("X-Trino-Client-Capabilities", "PARAMETRIC_DATETIME"),
        ];
        if let Some(c) = &catalog {
            headers.push(("X-Trino-Catalog", c));
        }
        let login = self.login.clone();
        if let Some(l) = &login {
            headers.push(("Authorization", l));
        }
        let from = Instant::now();
        loop {
            let s = (self.http).send(method, path, &headers, body.map(str::as_bytes), PAGE)?;
            let status = s.meta.status;
            let body = self.http.body(s)?;
            match status {
                200 | 204 => return Ok(body),
                429 | 502..=504 if from.elapsed() < waits => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                n => {
                    let said = String::from_utf8_lossy(&body);
                    let said: String = said.trim().chars().take(500).collect();
                    let state = match n {
                        401 => "28P01",
                        403 => "42501",
                        429 | 502..=504 => "57P03",
                        _ => "08P01",
                    };
                    return Err(Error::with_state(state, format!("Trino: HTTP {n}: {said}")));
                }
            }
        }
    }

    /// Takes in a page.
    fn page(&mut self, body: &[u8]) -> Result<()> {
        let page = Json::of(body)?;
        self.next = None;
        if let Some(e) = page.get("error")? {
            let text = |n: &str| e.get(n)?.map_or(Ok(None), |t| t.text());
            let name = text("errorName")?.unwrap_or_default();
            let said = text("message")?.unwrap_or_default();
            let said: String = said.chars().take(2000).collect();
            return Err(Error::with_state(
                state(&name),
                format!("Trino: {said} ({name})"),
            ));
        }
        if self.columns.is_empty()
            && let Some(cs) = page.get("columns")?
        {
            for c in cs.elements()? {
                let t = c.get("type")?.ok_or_else(malformed)?.text()?;
                self.columns.push(t.ok_or_else(malformed)?);
            }
        }
        if let Some(d) = page.get("data")? {
            self.rows = d.elements()?.iter().map(|r| r.0.to_string()).collect();
        }
        if let Some(n) = page.get("updateCount")? {
            self.changed = n.0.parse().map_err(|_| malformed())?;
        }
        if let Some(u) = page.get("nextUri")? {
            self.next = Some(path(&u.text()?.ok_or_else(malformed)?)?);
        }
        Ok(())
    }

    /// The next page with rows; `false`: there is none.
    fn more(&mut self) -> Result<bool> {
        let from = Instant::now();
        while self.rows.is_empty() {
            let Some(next) = self.next.take() else {
                return Ok(false);
            };
            if from.elapsed() > self.http.target().read_timeout {
                self.next = Some(next);
                self.abandon()?;
                return Err(Error::with_state("57014", "Trino: no rows in time"));
            }
            let body = self.ask("GET", &next, None)?;
            self.page(&body)?;
        }
        Ok(true)
    }
}

/// A value of a column that is `there` of the type `t`.
fn value(j: Json<'_>, there: &str, t: DataType) -> Result<Value> {
    let Some(s) = j.text()? else {
        return Ok(Value::Null);
    };
    match t {
        DataType::Text if there.starts_with("char(") => {
            // (Blanks at its end say nothing; they come to its length.)
            Ok(Value::Text(s.trim_end_matches(' ').to_string()))
        }
        DataType::Text => Ok(Value::Text(s)),
        DataType::Bytea => Value::from_text(&format!("\\x{s}"), t),
        DataType::TimestampTz => Value::from_text(&format!("{s}+00"), t),
        t => Value::from_text(&s, t),
    }
}

impl Link for Client {
    fn release(&self) -> String {
        format!("Trino {}", self.version)
    }

    fn encrypted(&self) -> bool {
        self.http.encrypted()
    }

    fn execute(&mut self, sql: &str) -> Result<u64> {
        self.query(sql)?;
        // (To its last page: only then is it done.)
        while self.more()? {
            self.rows.clear();
        }
        Ok(self.changed)
    }

    fn query(&mut self, sql: &str) -> Result<()> {
        self.columns.clear();
        self.rows.clear();
        self.next = None;
        self.changed = 0;
        let body = self.ask("POST", "/v1/statement", Some(sql))?;
        self.page(&body)
    }

    fn row(&mut self, types: &[DataType]) -> Result<Option<Row>> {
        if !self.more()? {
            return Ok(None);
        }
        let Some(r) = self.rows.pop_front() else {
            return Ok(None);
        };
        let fields = Json(&r).elements()?;
        if fields.len() != types.len() || self.columns.len() != types.len() {
            return Err(malformed());
        }
        (fields.into_iter().zip(&self.columns).zip(types))
            .map(|((f, c), t)| value(f, c, *t))
            .collect::<Result<Row>>()
            .map(Some)
    }

    fn abandon(&mut self) -> Result<()> {
        self.rows.clear();
        if let Some(next) = self.next.take() {
            // The query is ended there.
            self.ask("DELETE", &next, None)?;
        }
        Ok(())
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.abandon();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_login_and_a_page() {
        for (b, s) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
        ] {
            assert_eq!(base64(b.as_bytes()), s);
        }
        assert_eq!(path("https://other:1/v1/x?a=b").unwrap(), "/v1/x?a=b");
        assert!(path("https://other").is_err() && path("/v1").is_err());
    }
}
