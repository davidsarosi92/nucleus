//! gRPC for nucleus (PLAN.md §M16.6b P1, D20): a front end, `grpc`
//! (`--grpc`, `127.0.0.1:20040`), serving `nucleus.v1.Nucleus` over
//! HTTP/2 (`nucleus-http-serve`'s, synchronous) — cleartext with prior
//! knowledge, or TLS offering `h2` (ALPN).
//!
//! ```sh
//! nucleus server ./mydb --grpc
//! grpcurl -plaintext -import-path proto -proto nucleus/v1/nucleus.proto \
//!   -H 'authorization: Basic bnVjbGV1czpudWNsZXVz' \
//!   -d '{"sql": "SELECT 1 AS one"}' 127.0.0.1:20040 nucleus.v1.Nucleus/Query
//! ```
//!
//! - `Query`: one statement and its parameters; a server stream of
//!   replies — the columns first, rows in batches of about 64 KiB as the
//!   executor produces them (under the client's flow control: a result
//!   never has to fit in memory), the command tag last.
//! - `Subscribe`: a live query (§M16.6) — its rows, then each commit's
//!   batch (`deleted`, `inserted`), until the call is cancelled; a large
//!   batch in parts (`more`).
//! - Each call is a session logged in as its caller (the metadata
//!   `authorization`, `nucleus-database`, `nucleus-user`), as at `/ncp`:
//!   the throttle, the audit, the database's privileges, row-level
//!   security and statement budget; `grpc-timeout` is its
//!   `statement_timeout`.  Errors are gRPC statuses by SQLSTATE, the
//!   SQLSTATE in the trailer `nucleus-sqlstate`.
//!
//! The service's definition is [`PROTO`] (`proto/nucleus/v1/nucleus.proto`).

pub mod proto;
pub mod status;

use std::io;
use std::net::{IpAddr, TcpStream};
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nucleus_http_serve::Request;
use nucleus_http_serve::h2::{self, Response};
use nucleus_kv::Kv;
use nucleus_server::transport::TLS_HANDSHAKE;
use nucleus_server::{Config, FrontEnd};
use nucleus_sql::ext::{OutColumn, Output, Row, Session, Sink, Value};
use nucleus_web::Logins;

use crate::proto::Writer;
use crate::status::{Code, Status};

/// Where it listens unless told otherwise.
pub const DEFAULT_ADDR: &str = "127.0.0.1:20040";

/// The service's full name.
pub const SERVICE: &str = "nucleus.v1.Nucleus";

/// The service's definition.
pub const PROTO: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/proto/nucleus/v1/nucleus.proto"
));

/// The front end.
#[derive(Debug, Clone, Copy)]
pub struct Grpc {
    /// HTTP/2's limits: streams at once, a request's size.
    pub limits: h2::Limits,
    /// A reply's rows before it is sent (bytes, about).
    pub batch: usize,
    /// How long a subscription's wait for a commit lasts before it looks
    /// whether its call was cancelled.
    pub slice: Duration,
}

impl Default for Grpc {
    fn default() -> Self {
        Self {
            limits: h2::Limits::default(),
            batch: 64 << 10,
            slice: Duration::from_millis(250),
        }
    }
}

/// How long a connection may take to say its first byte.
const FIRST_BYTE: Duration = Duration::from_secs(30);

impl FrontEnd for Grpc {
    fn name(&self) -> &str {
        "grpc"
    }

    fn default_addr(&self) -> String {
        DEFAULT_ADDR.into()
    }

    fn handle(
        &self,
        stream: TcpStream,
        kv: Arc<dyn Kv>,
        config: &Config,
        id: u32,
    ) -> io::Result<()> {
        let peer: Option<IpAddr> = stream.peer_addr().ok().map(|a| a.ip());
        let control = stream.try_clone()?;
        stream.set_read_timeout(Some(FIRST_BYTE))?;
        let mut first = [0u8; 1];
        if stream.peek(&mut first)? == 0 {
            return Ok(());
        }
        let (stream, tls): (Box<dyn h2::Stream>, _) = if first[0] == TLS_HANDSHAKE {
            let Some(t) = &config.tls else {
                return Ok(());
            };
            // Clients name `h2`, or nothing (HTTP/2 then all the same).
            let (secured, _) = t.accept_offering(stream, &[b"h2"])?;
            (Box::new(secured.stream), Some(secured.info))
        } else {
            (Box::new(stream), None)
        };
        control.set_read_timeout(None)?;
        let base = Request {
            method: "POST".into(),
            target: "/".into(),
            version: "HTTP/2".into(),
            headers: Vec::new(),
            body: Vec::new(),
        };
        let logins = Arc::new(Logins::new(base, kv, config.clone(), id, peer, tls, "grpc"));
        let me = *self;
        let handler: h2::Handler = Arc::new(move |req, res| me.call(&logins, req, res));
        h2::serve(stream, control, self.limits, handler)
    }
}

/// A call's answer: its head sent with the first message, its status in
/// the trailers (or alone, before any message).
struct Out {
    res: Response,
    started: bool,
}

impl Out {
    fn send(&mut self, message: &[u8]) -> io::Result<()> {
        if !self.started {
            self.res.headers(
                &[
                    (":status", "200"),
                    ("content-type", "application/grpc"),
                    ("grpc-accept-encoding", "identity"),
                ],
                false,
            )?;
            self.started = true;
        }
        self.res.data(&proto::framed(message), false)
    }

    fn finish(mut self, status: Status) {
        let code = (status.code as u32).to_string();
        let message = status::percent(&status.message);
        let mut fields: Vec<(&str, &str)> = Vec::new();
        if !self.started {
            fields.extend([(":status", "200"), ("content-type", "application/grpc")]);
        }
        fields.push(("grpc-status", &code));
        if !status.message.is_empty() {
            fields.push(("grpc-message", &message));
        }
        if let Some(s) = &status.sqlstate {
            fields.push(("nucleus-sqlstate", s));
        }
        let _ = self.res.headers(&fields, true);
    }
}

/// A `grpc-timeout`: digits and a unit (`H`, `M`, `S`, `m`, `u`, `n`).
fn timeout(v: &str) -> Option<Duration> {
    let (n, unit) = v.split_at_checked(v.len().checked_sub(1)?)?;
    if n.is_empty() || n.len() > 8 {
        return None;
    }
    let n: u64 = n.parse().ok()?;
    Some(match unit {
        "H" => Duration::from_secs(n * 3600),
        "M" => Duration::from_secs(n * 60),
        "S" => Duration::from_secs(n),
        "m" => Duration::from_millis(n),
        "u" => Duration::from_micros(n),
        "n" => Duration::from_nanos(n),
        _ => return None,
    })
}

/// A value for a request's query string.
fn query_value(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq)]
enum Method {
    Query,
    Subscribe,
}

impl Grpc {
    fn call(&self, logins: &Logins, req: Request, res: Response) {
        if req.method != "POST" {
            let mut res = res;
            let _ = res.headers(&[(":status", "405"), ("allow", "POST")], true);
            return;
        }
        if !req
            .header("content-type")
            .is_some_and(|c| c.starts_with("application/grpc"))
        {
            let mut res = res;
            let _ = res.headers(&[(":status", "415")], true);
            return;
        }
        // Held: an answer's head, messages and trailers go out together
        // (a call by a key: one write); a change at once (`change`).
        let mut res = res;
        res.hold();
        let out = Out {
            res,
            started: false,
        };
        let method = match req.path().strip_prefix(&format!("/{SERVICE}/")) {
            Some("Query") => Method::Query,
            Some("Subscribe") => Method::Subscribe,
            _ => {
                return out.finish(Status::new(
                    Code::Unimplemented,
                    format!(
                        "no method {} here ({SERVICE}: Query, Subscribe)",
                        req.path()
                    ),
                ));
            }
        };
        match self.answer(logins, &req, method, out) {
            Ok(()) => {}
            Err((out, status)) => out.finish(status),
        }
    }

    fn answer(
        &self,
        logins: &Logins,
        req: &Request,
        method: Method,
        out: Out,
    ) -> Result<(), (Out, Status)> {
        macro_rules! check {
            ($e:expr) => {
                match $e {
                    Ok(v) => v,
                    Err(s) => return Err((out, s)),
                }
            };
        }
        if let Some(e) = req.header("grpc-encoding").filter(|e| *e != "identity") {
            return Err((
                out,
                Status::new(
                    Code::Unimplemented,
                    format!("no {e} compression here (identity only)"),
                ),
            ));
        }
        let deadline = req.header("grpc-timeout").and_then(timeout);
        let started = Instant::now();
        let message = check!(proto::unframe(&req.body).map_err(Status::invalid));
        let (sql, params) = check!(proto::query_request(message).map_err(Status::invalid));
        // The caller as the metadata names it.
        let mut target = String::from("/?client=grpc");
        for (key, param) in [("nucleus-database", "database"), ("nucleus-user", "user")] {
            if let Some(v) = req.header(key) {
                target.push_str(&format!("&{param}={}", query_value(v)));
            }
        }
        let named = Request {
            method: "POST".into(),
            target,
            version: "HTTP/2".into(),
            headers: req
                .headers
                .iter()
                .filter(|(k, _)| k == "authorization")
                .cloned()
                .collect(),
            body: Vec::new(),
        };
        let mut session = check!(logins.session_for(&named).map_err(Status::refused));
        let parsed = check!(session.parse(&sql).map_err(Status::from));
        if parsed.len() != 1 {
            return Err((
                out,
                Status::new(
                    Code::InvalidArgument,
                    format!("one statement is run by a call, not {}", parsed.len()),
                ),
            ));
        }
        if let Some(d) = deadline {
            let left = d.saturating_sub(started.elapsed()).as_millis().max(1);
            let set = format!("SET statement_timeout = '{left}ms'");
            check!(run(&mut session, &set, &[]).map_err(Status::from));
        }
        match method {
            Method::Query => self.query(&mut session, &parsed[0].0, &params, out),
            Method::Subscribe => {
                let deadline = deadline.map(|d| started + d);
                self.subscribe(&mut session, &parsed[0].1, &params, deadline, out)
            }
        }
    }

    fn query(
        &self,
        session: &mut Session,
        stmt: &nucleus_sql::ext::Statement,
        params: &[Value],
        out: Out,
    ) -> Result<(), (Out, Status)> {
        let mut sink = Replies {
            out,
            columns: None,
            sent_columns: false,
            rows: Writer::default(),
            batch: self.batch,
            failed: false,
        };
        let ran = session.run_into(stmt, params, &mut sink);
        let Replies {
            mut out,
            columns,
            sent_columns,
            rows,
            failed,
            ..
        } = sink;
        if failed {
            // The client went, or cancelled: nothing more to say.
            return Ok(());
        }
        let tag = match ran {
            Ok(tag) => tag,
            Err(e) => return Err((out, Status::from(e))),
        };
        let mut last = Writer::default();
        if let (Some(c), false) = (&columns, sent_columns) {
            proto::put_columns(&mut last, 1, c);
        }
        last.0.extend_from_slice(&rows.0);
        last.bytes(3, tag.as_bytes());
        if out.send(&last.0).is_err() {
            return Ok(());
        }
        out.finish(Status::ok());
        Ok(())
    }

    fn subscribe(
        &self,
        session: &mut Session,
        sql: &str,
        params: &[Value],
        deadline: Option<Instant>,
        mut out: Out,
    ) -> Result<(), (Out, Status)> {
        let first = match run(session, &format!("SUBSCRIBE grpc AS {sql}"), params) {
            Ok(Output::Rows { columns, rows }) => (columns, rows),
            Ok(Output::Command(_)) => {
                return Err((
                    out,
                    Status::new(Code::InvalidArgument, "a live query is a query"),
                ));
            }
            Err(e) => return Err((out, Status::from(e))),
        };
        let columns: Vec<OutColumn> = first.0.into_iter().skip(2).collect();
        if self.change(&mut out, Some(&columns), first.1).is_err() {
            return Ok(());
        }
        let wait = format!("CHANGES grpc WAIT {}", self.slice.as_millis().max(1));
        loop {
            if out.res.cancelled() {
                return Ok(());
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err((
                    out,
                    Status::new(Code::DeadlineExceeded, "the call's deadline passed"),
                ));
            }
            let rows = match run(session, &wait, &[]) {
                Ok(Output::Rows { rows, .. }) => rows,
                Ok(Output::Command(_)) => Vec::new(),
                Err(e) => return Err((out, Status::from(e))),
            };
            if !rows.is_empty() && self.change(&mut out, None, rows).is_err() {
                return Ok(());
            }
        }
    }

    /// A batch (rows `nc_ts`, `nc_diff`, the columns) sent as `Change`s:
    /// the first `columns` and `snapshot`; parts of about `batch` bytes.
    fn change(
        &self,
        out: &mut Out,
        columns: Option<&[OutColumn]>,
        rows: Vec<Row>,
    ) -> io::Result<()> {
        let ts = match rows.first().and_then(|r| r.first()) {
            Some(Value::Int(t)) => *t,
            _ => 0,
        };
        let mut body = Writer::default();
        let mut parts = Vec::new();
        for r in &rows {
            let diff = match r.get(1) {
                Some(Value::Int(d)) => *d,
                _ => continue,
            };
            let field = if diff < 0 { 3 } else { 4 };
            for _ in 0..diff.unsigned_abs() {
                proto::put_row(&mut body, field, &r[2..]);
            }
            if body.0.len() >= self.batch {
                parts.push(std::mem::take(&mut body));
            }
        }
        if !body.0.is_empty() || parts.is_empty() {
            parts.push(body);
        }
        let n = parts.len();
        for (i, part) in parts.into_iter().enumerate() {
            let mut m = Writer::default();
            m.int(1, ts);
            if let (Some(c), 0) = (columns, i) {
                proto::put_columns(&mut m, 2, c);
            }
            m.0.extend_from_slice(&part.0);
            if columns.is_some() {
                m.int(5, 1);
            }
            if i + 1 < n {
                m.int(6, 1);
            }
            out.send(&m.0)?;
        }
        out.res.flush()
    }
}

/// One statement of `sql` run.
fn run(session: &mut Session, sql: &str, params: &[Value]) -> nucleus_sql::ext::Result<Output> {
    let parsed = session.parse(sql)?;
    match parsed.first() {
        Some((stmt, _)) => session.run(stmt, params),
        None => Ok(Output::Command(String::new())),
    }
}

/// `Query`'s replies, sent as the rows come.
struct Replies {
    out: Out,
    columns: Option<Vec<OutColumn>>,
    sent_columns: bool,
    rows: Writer,
    batch: usize,
    /// A send failed: the client went or cancelled.
    failed: bool,
}

impl Sink for Replies {
    fn columns(&mut self, columns: &[OutColumn]) -> nucleus_sql::ext::Result<()> {
        self.columns = Some(columns.to_vec());
        Ok(())
    }

    fn row(&mut self, row: Row) -> nucleus_sql::ext::Result<ControlFlow<()>> {
        proto::put_row(&mut self.rows, 2, &row);
        if self.rows.0.len() < self.batch {
            return Ok(ControlFlow::Continue(()));
        }
        let mut m = Writer::default();
        if let (Some(c), false) = (&self.columns, self.sent_columns) {
            proto::put_columns(&mut m, 1, c);
            self.sent_columns = true;
        }
        m.0.append(&mut self.rows.0);
        if self.out.send(&m.0).is_err() {
            self.failed = true;
            return Ok(ControlFlow::Break(()));
        }
        Ok(ControlFlow::Continue(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeouts_as_grpc_writes_them() {
        assert_eq!(timeout("100m"), Some(Duration::from_millis(100)));
        assert_eq!(timeout("2S"), Some(Duration::from_secs(2)));
        assert_eq!(timeout("1H"), Some(Duration::from_secs(3600)));
        assert_eq!(timeout("3M"), Some(Duration::from_secs(180)));
        assert_eq!(timeout("5u"), Some(Duration::from_micros(5)));
        assert_eq!(timeout("7n"), Some(Duration::from_nanos(7)));
        for bad in ["", "m", "123456789m", "10x", "-1m", "1.5S"] {
            assert_eq!(timeout(bad), None, "{bad}");
        }
        assert_eq!(query_value("a b&c=é"), "a%20b%26c%3D%C3%A9");
    }
}
