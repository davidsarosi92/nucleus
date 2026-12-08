// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! MCP over HTTP: the Streamable HTTP transport (MCP 2025-03-26 and
//! 2025-06-18), a service of the `web` front end at `/mcp` (nucleus
//! PLAN.md §M14.10, D19).
//!
//! A remote MCP client — an assistant that cannot start `nucleus mcp` on
//! the database's machine — `POST`s JSON-RPC messages to `/mcp` and reads
//! each request's answer as one JSON body.  Every request logs in as the
//! web front end's other services do (`Authorization: Basic` or `Bearer`,
//! `?database=`), with the same roles, access rules and budgets, and runs
//! in that caller's session: the tools are `nucleus mcp`'s, their reads
//! read-only.  The server keeps no MCP session (it gives no
//! `Mcp-Session-Id`), so any request may come on any connection, and it
//! opens no stream of its own (`GET` is `405`): no tool sends progress or
//! asks the client anything.
//!
//! A browser's request names its page's origin: one not allowed is
//! refused (`403`), as the transport asks, so that a page rebinding a
//! name of its own to a server on this machine cannot use it.  Allowed are
//! a request with no `Origin` (not a browser's), the loopback's pages
//! (`http://localhost:…`, `127.0.0.1`, `[::1]`), and the origins
//! [`Mcp::allow_origin`] names.

use nucleus_http_serve::Request;
use nucleus_sql::ext::{Output, Session, read_only};
use nucleus_web::{Call, Reply, Service};
use serde_json::Value as Json;

use crate::{Answer, Database, Failure, Options, PROTOCOL_VERSIONS, Server, parse_error};

/// The service: `/mcp` on the `web` front end.
#[derive(Clone, Debug, Default)]
pub struct Mcp {
    options: Options,
    origins: Vec<String>,
}

impl Mcp {
    /// The service, offering what `options` allow.
    pub fn new(options: Options) -> Self {
        Self {
            options,
            origins: Vec::new(),
        }
    }

    /// Also takes requests from pages of `origin` (`https://app.example`).
    pub fn allow_origin(mut self, origin: &str) -> Self {
        self.origins.push(origin.trim_end_matches('/').to_string());
        self
    }

    /// Whether a request from `origin` is taken.
    fn allowed(&self, origin: &str) -> bool {
        let origin = origin.trim_end_matches('/');
        if self.origins.iter().any(|o| o.eq_ignore_ascii_case(origin)) {
            return true;
        }
        // The loopback's pages, on any port.
        let Some(rest) = origin
            .strip_prefix("http://")
            .or_else(|| origin.strip_prefix("https://"))
        else {
            return false;
        };
        let host = match rest.strip_prefix('[') {
            Some(v6) => v6.split(']').next().unwrap_or_default(),
            None => rest.split(':').next().unwrap_or_default(),
        };
        host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
    }
}

impl Service for Mcp {
    fn path(&self) -> &str {
        "/mcp"
    }

    fn name(&self) -> &str {
        "mcp"
    }

    fn methods(&self) -> &str {
        "POST"
    }

    fn serve(&self, req: &Request, call: &mut Call<'_>) -> Reply {
        if let Some(origin) = req.header("origin")
            && !self.allowed(origin)
        {
            return Reply::text(
                403,
                &format!("requests from {origin} are not taken (MCP: the Origin is checked)"),
            );
        }
        if req.path() != "/mcp" {
            return Reply::text(404, "MCP is served at /mcp");
        }
        if req.method != "POST" {
            // No stream of the server's own, and no session to end.
            return Reply::text(405, "MCP over HTTP: POST JSON-RPC messages to /mcp")
                .header("Allow", "POST");
        }
        if let Some(v) = req.header("mcp-protocol-version")
            && !PROTOCOL_VERSIONS.contains(&v.trim())
        {
            let known = PROTOCOL_VERSIONS.join(", ");
            return Reply::text(
                400,
                &format!("MCP-Protocol-Version {v} is not spoken here ({known})"),
            );
        }
        let media = req.header("content-type").unwrap_or_default();
        if !media
            .split(';')
            .next()
            .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"))
        {
            return Reply::text(415, "a request to /mcp is application/json: JSON-RPC");
        }
        if !accepts_json(req) {
            return Reply::text(406, "/mcp answers application/json");
        }
        let msg: Json = match serde_json::from_slice(&req.body) {
            Ok(m) => m,
            Err(e) => return Reply::json(400, parse_error(&e).to_string().into_bytes()),
        };
        let mut session = match call.session() {
            Ok(s) => s,
            Err(refused) => return refused,
        };
        let answer = {
            let mut db = Over(&mut session);
            Server::new(&mut db, self.options.clone()).handle_json(msg)
        };
        // As a login leaves it (the tools' statement_timeout), and given
        // back for the connection's next request (issue #28).
        if session.execute("RESET ALL").is_ok() {
            call.done(session);
        }
        match answer {
            Some(a) => Reply::json(200, a.to_string().into_bytes()),
            // Notifications and responses only: taken.
            None => Reply::new(202, "application/json", Vec::new()),
        }
    }
}

/// Whether the request takes a JSON answer (`Accept`, if it says).
fn accepts_json(req: &Request) -> bool {
    let Some(accept) = req.header("accept") else {
        return true;
    };
    accept.split(',').any(|m| {
        let m = m.split(';').next().unwrap_or_default().trim();
        ["application/json", "application/*", "*/*"]
            .iter()
            .any(|t| m.eq_ignore_ascii_case(t))
    })
}

/// The caller's session as the tools' database.
struct Over<'a>(&'a mut Session);

impl Database for Over<'_> {
    fn run(&mut self, sql: &str, only_reads: bool) -> Vec<Result<Answer, Failure>> {
        let failure = |e: nucleus_sql::ext::Error| Failure {
            code: e.code.into(),
            message: e.message,
            hint: e.hint,
        };
        let parsed = match self.0.parse(sql) {
            Ok(p) => p,
            Err(e) => return vec![Err(failure(e))],
        };
        // Every statement is a read, or nothing runs.
        if only_reads && !parsed.iter().all(|(s, _)| read_only(s)) {
            return vec![Err(Failure {
                code: "25006".into(),
                message: "this tool runs reads only (queries, EXPLAIN, SHOW, ANALYZE QUERY)".into(),
                hint: Some("Writes go through the execute tool, if the server offers it.".into()),
            })];
        }
        let mut out = Vec::new();
        for (stmt, text) in parsed.iter() {
            self.0.note_text(text);
            match self.0.run(stmt, &[]) {
                Ok(Output::Command(tag)) => out.push(Ok(Answer::Command(tag))),
                Ok(Output::Rows { columns, rows }) => out.push(Ok(Answer::Rows {
                    types: columns.iter().map(|c| c.ty.name().to_string()).collect(),
                    columns: columns.into_iter().map(|c| c.name).collect(),
                    rows: rows
                        .into_iter()
                        .map(|r| {
                            r.into_iter()
                                .map(|v| (!v.is_null()).then(|| v.render()))
                                .collect()
                        })
                        .collect(),
                })),
                Err(e) => {
                    out.push(Err(failure(e)));
                    break;
                }
            }
        }
        out
    }
}
