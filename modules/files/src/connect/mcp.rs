// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! `mcp`: a Model Context Protocol server's tools as tables (PLAN.md
//! §M24.5 Y7).
//!
//! ```sql
//! SELECT name, description FROM read_mcp('https://tools.example/mcp');
//! SELECT * FROM read_mcp('https://tools.example/mcp', tool => 'search',
//!                        arguments => '{"limit": 20}', path => 'results',
//!                        columns => 'title text, url text, score float');
//! CREATE SERVER tools FOREIGN DATA WRAPPER mcp
//!     OPTIONS (url 'https://tools.example/mcp', secret 'tools_token');
//! CREATE FOREIGN TABLE weather (city text, temp float, sky text)
//!     SERVER tools OPTIONS (tool 'forecast', params 'city');
//! SELECT * FROM weather WHERE city IN ('Budapest', 'Wien');
//! ```
//!
//! - The server is spoken to over Streamable HTTP: `initialize` (its
//!   session id, if it gives one, sent back), `notifications/initialized`,
//!   then `tools/list` or `tools/call`, each a JSON-RPC request POSTed,
//!   its answer JSON or a stream of server-sent events; the session ended
//!   (`DELETE`) when done.
//! - Without `tool`: the server's tools, a row each — `name`, `title`,
//!   `description`, `input_schema` and `output_schema` (JSON text),
//!   `read_only` (its `readOnlyHint`).
//! - With `tool`: its result's rows — the items of `structuredContent`
//!   (at `path`, as `http_json` finds them), else of its one text content
//!   when that is JSON, else each content block a row (`type`, `text`,
//!   `mimeType`, …).  An error result is an error.  `arguments` (a JSON
//!   object) is sent; key columns (`params`, as `http_json`'s) bound by
//!   `=` or `IN` become arguments too, one call a value.
//! - Columns: `columns` declared, else sampled by calling the tool — only
//!   a tool the server marks read-only (`readOnlyHint`); another needs
//!   its columns declared, so that planning never runs a tool that
//!   changes something.
//! - Credentials: the secret as `Authorization: Bearer …` (or in
//!   `header_name`), to the server's URL only: redirects are not followed.
//!
//! Written from the Model Context Protocol specification (2025-06-18:
//! "Lifecycle", "Transports", "Tools"); no client's code read.

use std::time::Instant;

use nucleus_sql::ext::foreign::{
    Conjunct, Connector, Context, Location, Options, Request, Rows, SourceColumn, Support,
};
use nucleus_sql::ext::{DataType, Error, Result, Row, Value};

use super::http_json::{Param, bound_values, declared, items, params};
use super::{Access, Filtered, Json, SAMPLE_ROWS, io, json_columns, json_row};

/// The protocol version asked for.
const VERSION: &str = "2025-06-18";
/// The most bytes one answer may have.
const ANSWER_LIMIT: usize = 64 << 20;
/// Calls one read makes at most (key columns' values).
const MAX_CALLS: usize = 100;
/// `tools/list` pages read at most.
const MAX_PAGES: usize = 100;

/// The options, read.
struct Tool {
    url: String,
    tool: Option<String>,
    arguments: Vec<(String, Json)>,
    params: Vec<Param>,
    path: Option<String>,
    header: Option<String>,
    declared: Option<Vec<SourceColumn>>,
}

impl Tool {
    fn of(o: &Options) -> Result<Tool> {
        let url = o
            .get("location")
            .or_else(|| o.get("url"))
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .ok_or_else(|| {
                Error::invalid_parameter("an MCP server is named by its URL: OPTIONS (url '…')")
            })?
            .to_string();
        let lower = url.to_ascii_lowercase();
        if !lower.starts_with("https://") && !lower.starts_with("http://") {
            return Err(Error::invalid_parameter(format!(
                "an MCP server's URL is http(s), not \"{url}\""
            )));
        }
        nucleus_http::Url::parse(&url)
            .map_err(|e| Error::invalid_parameter(format!("{url}: {e}")))?;
        let arguments = match o.get("arguments").map(str::trim) {
            None | Some("") => Vec::new(),
            Some(a) => match Json::parse(a) {
                Ok(Json::Object(f)) => f,
                _ => {
                    return Err(Error::invalid_parameter(
                        "arguments is a JSON object: arguments '{\"limit\": 10}'",
                    ));
                }
            },
        };
        let params = match o.get("params") {
            Some(p) => params(p)?,
            None => Vec::new(),
        };
        let tool = o
            .get("tool")
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string);
        if tool.is_none() && !params.is_empty() {
            return Err(Error::invalid_parameter(
                "params are a tool's arguments: name the tool",
            ));
        }
        let header = match o.get("header_name").map(str::trim) {
            None | Some("") => None,
            Some(h)
                if h.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)) =>
            {
                Some(h.to_string())
            }
            Some(h) => {
                return Err(Error::invalid_parameter(format!(
                    "option header_name must be a header's name, not \"{h}\""
                )));
            }
        };
        Ok(Tool {
            url,
            tool,
            arguments,
            params,
            path: o
                .get("path")
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_string),
            header,
            declared: o.get("columns").map(declared).transpose()?,
        })
    }
}

/// An HTTP answer: its status, headers and body.
type Answer = (u16, Vec<(String, String)>, Vec<u8>);

/// A call's items, with the key columns' values it was made for.
type Called = (Vec<(usize, Value)>, Vec<Json>);

/// A session with the server.
struct Client<'a> {
    access: &'a Access,
    url: &'a str,
    header: Option<&'a str>,
    session: Option<String>,
    version: Option<String>,
    next: u64,
    deadline: Option<Instant>,
}

impl<'a> Client<'a> {
    fn open(access: &'a Access, t: &'a Tool, deadline: Option<Instant>) -> Result<Client<'a>> {
        let mut c = Client {
            access,
            url: &t.url,
            header: t.header.as_deref(),
            session: None,
            version: None,
            next: 1,
            deadline,
        };
        let init = Json::Object(vec![
            ("protocolVersion".into(), Json::Str(VERSION.into())),
            ("capabilities".into(), Json::Object(Vec::new())),
            (
                "clientInfo".into(),
                Json::Object(vec![
                    ("name".into(), Json::Str("nucleus".into())),
                    (
                        "version".into(),
                        Json::Str(env!("CARGO_PKG_VERSION").into()),
                    ),
                ]),
            ),
        ]);
        let r = c.call("initialize", init)?;
        c.version = r
            .get("protocolVersion")
            .and_then(|v| match v {
                Json::Str(s) => Some(s.clone()),
                _ => None,
            })
            .or(Some(VERSION.into()));
        c.post(&message(None, "notifications/initialized", None), None)?;
        Ok(c)
    }

    /// A request's result.
    fn call(&mut self, method: &str, params: Json) -> Result<Json> {
        let id = self.next;
        self.next += 1;
        let answer = self
            .post(&message(Some(id), method, Some(params)), Some(id))?
            .ok_or_else(|| Error::io(format!("{}: {method}: no answer", self.url)))?;
        if let Some(e) = answer.get("error") {
            let msg = e.get("message").map(Json::text).unwrap_or_default();
            let code = e.get("code").map(Json::text).unwrap_or_default();
            return Err(Error::io(format!(
                "{}: {method}: {} ({code})",
                self.url,
                msg.trim_matches('"')
            )));
        }
        answer.get("result").cloned().ok_or_else(|| {
            Error::io(format!(
                "{}: {method}: an answer without a result",
                self.url
            ))
        })
    }

    /// POSTs a message: the answer to `id` (`None` for a notification).
    fn post(&mut self, body: &str, id: Option<u64>) -> Result<Option<Json>> {
        let (status, headers, bytes) = self.send("POST", Some(body.as_bytes()))?;
        if let Some(s) = header(&headers, "mcp-session-id")
            && self.session.is_none()
        {
            self.session = Some(s.to_string());
        }
        let Some(id) = id else {
            return if (200..300).contains(&status) {
                Ok(None)
            } else {
                Err(Error::io(format!("{}: HTTP {status}", self.url)))
            };
        };
        if !(200..300).contains(&status) {
            let excerpt: String = String::from_utf8_lossy(&bytes).chars().take(200).collect();
            let e = Error::io(format!("{}: HTTP {status}: {excerpt}", self.url));
            return Err(match status {
                401 | 403 => e.with_hint("the server refused the request: check the secret"),
                _ => e,
            });
        }
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| Error::untranslatable(format!("{}: the answer is not UTF-8", self.url)))?;
        let sse = header(&headers, "content-type")
            .is_some_and(|c| c.to_ascii_lowercase().starts_with("text/event-stream"));
        let docs: Vec<Json> = if sse {
            events(text)
                .into_iter()
                .filter_map(|d| Json::parse(&d).ok())
                .collect()
        } else {
            vec![
                Json::parse(text.trim_start_matches('\u{feff}')).map_err(|e| {
                    Error::invalid_text(format!("{}: the answer is not JSON: {e}", self.url))
                })?,
            ]
        };
        // The answer to this request (a batch's member too); a server's
        // own requests and notifications on the stream are let be.
        let mine = |d: &Json| {
            d.get("id").is_some_and(|v| v.text() == id.to_string())
                && (d.get("result").is_some() || d.get("error").is_some())
        };
        for d in docs {
            match d {
                Json::Array(batch) => {
                    if let Some(m) = batch.into_iter().find(mine) {
                        return Ok(Some(m));
                    }
                }
                d if mine(&d) => return Ok(Some(d)),
                _ => {}
            }
        }
        Err(Error::io(format!(
            "{}: no answer to request {id} in what the server sent",
            self.url
        )))
    }

    fn send(&self, method: &str, body: Option<&[u8]>) -> Result<Answer> {
        let url = self.url;
        self.access.policy.check(&Location::Url(url.to_string()))?;
        let mut timeout = self.access.timeout;
        let mut total = timeout * 4;
        if let Some(d) = self.deadline {
            let left = d.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::query_canceled(
                    "canceling statement due to statement timeout",
                ));
            }
            timeout = timeout.min(left);
            total = total.min(left);
        }
        let credential = match (&self.access.secret, self.header) {
            (Some(s), Some(h)) => Some((h, s.clone())),
            (Some(s), None) => Some(("Authorization", format!("Bearer {s}"))),
            (None, _) => None,
        };
        let mut headers: Vec<(&str, &str)> = vec![
            ("Accept", "application/json, text/event-stream"),
            ("Content-Type", "application/json"),
        ];
        if let Some((h, v)) = &credential {
            headers.push((h, v.as_str()));
        }
        if let Some(s) = &self.session {
            headers.push(("Mcp-Session-Id", s.as_str()));
        }
        if let Some(v) = &self.version {
            headers.push(("MCP-Protocol-Version", v.as_str()));
        }
        let private = self.access.policy.private_addresses(url);
        let allow_all = |_: std::net::IpAddr| true;
        let options = nucleus_http::Options {
            redirects: 0,
            approve: None,
            public_only: !private,
            allow: if private { Some(&allow_all) } else { None },
        };
        let request = nucleus_http::Request {
            method,
            url,
            headers: &headers,
            body,
            timeout,
            total: Some(total),
            limit: ANSWER_LIMIT,
            ..Default::default()
        };
        let stream = nucleus_http::open(&request, &options).map_err(|e| io(url, e))?;
        let meta = stream.meta.clone();
        let bytes = stream.bytes().map_err(|e| io(url, e))?;
        Ok((meta.status, meta.headers, bytes))
    }

    /// The session ended (as the server allows: an answer is not needed).
    fn close(self) {
        if self.session.is_some() {
            let _ = self.send("DELETE", None);
        }
    }
}

fn header<'h>(headers: &'h [(String, String)], name: &str) -> Option<&'h str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// A JSON-RPC message.
fn message(id: Option<u64>, method: &str, params: Option<Json>) -> String {
    let mut f = vec![("jsonrpc".to_string(), Json::Str("2.0".into()))];
    if let Some(id) = id {
        f.push(("id".into(), Json::Number(id.to_string())));
    }
    f.push(("method".into(), Json::Str(method.into())));
    if let Some(p) = params {
        f.push(("params".into(), p));
    }
    Json::Object(f).text()
}

/// The data of a stream of server-sent events (each event's `data:`
/// lines joined), as the HTML standard's event stream format has them.
fn events(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut data: Option<String> = None;
    for line in text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)) {
        if line.is_empty() {
            if let Some(d) = data.take() {
                out.push(d);
            }
            continue;
        }
        if line.starts_with(':') {
            continue;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        if field == "data" {
            match &mut data {
                Some(d) => {
                    d.push('\n');
                    d.push_str(value);
                }
                None => data = Some(value.to_string()),
            }
        }
    }
    if let Some(d) = data {
        out.push(d);
    }
    out
}

/// A value as a JSON argument.
fn argument(v: &Value) -> Json {
    match v {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Int(_) | Value::Float(_) | Value::Real(_) | Value::Numeric(_) => {
            Json::Number(v.render())
        }
        v => Json::Str(v.render()),
    }
}

/// The server's tools (every page of `tools/list`).
fn tools(c: &mut Client<'_>) -> Result<Vec<Json>> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let params = match &cursor {
            Some(cur) => Json::Object(vec![("cursor".into(), Json::Str(cur.clone()))]),
            None => Json::Object(Vec::new()),
        };
        let r = c.call("tools/list", params)?;
        if let Some(Json::Array(ts)) = r.get("tools") {
            out.extend(ts.iter().cloned());
        }
        match r.get("nextCursor") {
            Some(Json::Str(n)) if !n.is_empty() => cursor = Some(n.clone()),
            _ => return Ok(out),
        }
    }
    Err(Error::program_limit(format!(
        "{}: more than {MAX_PAGES} pages of tools",
        c.url
    )))
}

/// A tool as a row of the tool list's columns.
fn tool_item(t: &Json) -> Json {
    let s = |k: &str| t.get(k).cloned().unwrap_or(Json::Null);
    let as_text = |k: &str| match t.get(k) {
        Some(Json::Null) | None => Json::Null,
        Some(v) => Json::Str(v.text()),
    };
    let read_only = t
        .get("annotations")
        .and_then(|a| a.get("readOnlyHint"))
        .cloned()
        .unwrap_or(Json::Null);
    Json::Object(vec![
        ("name".into(), s("name")),
        ("title".into(), s("title")),
        ("description".into(), s("description")),
        ("input_schema".into(), as_text("inputSchema")),
        ("output_schema".into(), as_text("outputSchema")),
        ("read_only".into(), read_only),
    ])
}

fn list_columns() -> Vec<SourceColumn> {
    let c = |n: &str, ty| SourceColumn {
        name: n.into(),
        ty,
        nullable: true,
    };
    vec![
        c("name", DataType::Text),
        c("title", DataType::Text),
        c("description", DataType::Text),
        c("input_schema", DataType::Text),
        c("output_schema", DataType::Text),
        c("read_only", DataType::Bool),
    ]
}

/// A tool call's result as items.
fn result_items(r: Json, path: Option<&str>, url: &str, tool: &str) -> Result<Vec<Json>> {
    let content: Vec<Json> = match r.get("content") {
        Some(Json::Array(c)) => c.clone(),
        _ => Vec::new(),
    };
    let text = |c: &Json| match c.get("text") {
        Some(Json::Str(s)) => Some(s.clone()),
        _ => None,
    };
    if matches!(r.get("isError"), Some(Json::Bool(true))) {
        let msg: Vec<String> = content.iter().filter_map(text).collect();
        return Err(Error::io(format!(
            "{url}: the tool {tool} failed: {}",
            msg.join(" ")
        )));
    }
    if let Some(s) = r.get("structuredContent")
        && *s != Json::Null
    {
        return items(s.clone(), path, url);
    }
    if let [one] = content.as_slice()
        && let Some(t) = text(one)
        && let Ok(doc) = Json::parse(&t)
    {
        return items(doc, path, url);
    }
    if let Some(p) = path {
        return Err(Error::invalid_parameter(format!(
            "{url}: the tool {tool} returned no JSON to find {p} in"
        )));
    }
    Ok(content)
}

/// `mcp`: an MCP server's tools as tables.
pub struct Mcp;

impl Mcp {
    /// The calls' items: each binding of the key columns a call, the
    /// values it was bound to (for items without the columns).
    fn calls(
        &self,
        cx: &Context,
        o: &Options,
        t: &Tool,
        bindings: Vec<Vec<(usize, Value)>>,
    ) -> Result<Vec<Called>> {
        let access = Access::new(cx, o);
        let deadline = cx.time_left().map(|d| Instant::now() + d);
        let mut c = Client::open(&access, t, deadline)?;
        let mut out = Vec::new();
        let result = (|| -> Result<()> {
            let Some(tool) = &t.tool else {
                out.push((Vec::new(), tools(&mut c)?.iter().map(tool_item).collect()));
                return Ok(());
            };
            for b in bindings {
                let mut args = t.arguments.clone();
                for (p, v) in &b {
                    let name = &t.params[*p].name;
                    args.retain(|(k, _)| k != name);
                    args.push((name.clone(), argument(v)));
                }
                let r = c.call(
                    "tools/call",
                    Json::Object(vec![
                        ("name".into(), Json::Str(tool.clone())),
                        ("arguments".into(), Json::Object(args)),
                    ]),
                )?;
                let got = result_items(r, t.path.as_deref(), &t.url, tool)?;
                out.push((b, got));
            }
            Ok(())
        })();
        c.close();
        result.map(|_| out)
    }
}

impl Connector for Mcp {
    fn name(&self) -> &str {
        "mcp"
    }

    fn check(&self, o: &Options) -> Result<()> {
        if o.get("location").or_else(|| o.get("url")).is_none() {
            // A server's options: its tables give the rest.
            return Ok(());
        }
        Tool::of(o).map(|_| ())
    }

    fn locations(&self, o: &Options) -> Vec<Location> {
        match o.get("location").or_else(|| o.get("url")) {
            Some(u) => vec![Location::Url(u.trim().to_string())],
            None => Vec::new(),
        }
    }

    /// Key columns' `=` and `IN` are sent as arguments; every condition
    /// is checked here too.
    fn bid(&self, _: &Options, _: &[SourceColumn], _: &Conjunct) -> Support {
        Support::Exact
    }

    fn columns(&self, cx: &Context, o: &Options) -> Result<Vec<SourceColumn>> {
        let t = Tool::of(o)?;
        let Some(tool) = &t.tool else {
            return Ok(list_columns());
        };
        if let Some(d) = t.declared.clone() {
            return Ok(d);
        }
        let declare = "declare them: columns => 'name type, …' (or the foreign table's columns)";
        if t.params.iter().any(|p| !p.optional) {
            return Err(Error::invalid_column_reference(format!(
                "the columns of the tool {tool} cannot be sampled: its key columns need values"
            ))
            .with_hint(declare));
        }
        // Sampled only from a tool that changes nothing.
        let access = Access::new(cx, o);
        let deadline = cx.time_left().map(|d| Instant::now() + d);
        let mut c = Client::open(&access, &t, deadline)?;
        let listed = tools(&mut c);
        c.close();
        let read_only = listed?
            .iter()
            .find(|x| x.get("name").is_some_and(|n| *n == Json::Str(tool.clone())))
            .ok_or_else(|| Error::undefined_object(format!("{}: no tool {tool}", t.url)))?
            .get("annotations")
            .and_then(|a| a.get("readOnlyHint"))
            .is_some_and(|r| *r == Json::Bool(true));
        if !read_only {
            return Err(Error::invalid_column_reference(format!(
                "the tool {tool} is not marked read-only: it is not called to learn its columns"
            ))
            .with_hint(declare));
        }
        let mut got = self
            .calls(cx, o, &t, vec![Vec::new()])?
            .pop()
            .map(|(_, i)| i)
            .unwrap_or_default();
        got.truncate(SAMPLE_ROWS);
        let mut cols = json_columns(&got);
        for p in &t.params {
            if !cols.iter().any(|c| c.name == p.column) {
                cols.push(SourceColumn {
                    name: p.column.clone(),
                    ty: DataType::Text,
                    nullable: true,
                });
            }
        }
        if cols.is_empty() {
            return Err(Error::invalid_parameter(format!(
                "the tool {tool} returned nothing to take columns from"
            ))
            .with_hint(declare));
        }
        Ok(cols)
    }

    fn scan(
        &self,
        cx: &Context,
        o: &Options,
        cols: &[SourceColumn],
        req: &Request,
    ) -> Result<Rows> {
        let t = Tool::of(o)?;
        // Each key column's values: the calls are their combinations.
        let mut bindings: Vec<Vec<(usize, Value)>> = vec![Vec::new()];
        let mut keys = Vec::with_capacity(t.params.len());
        for (i, p) in t.params.iter().enumerate() {
            let c = cols
                .iter()
                .position(|c| c.name == p.column)
                .ok_or_else(|| {
                    Error::undefined_column(format!(
                        "key column \"{}\" (option params) is not a column",
                        p.column
                    ))
                })?;
            keys.push(c);
            match bound_values(c, &req.conjuncts) {
                Some(vals) => {
                    if bindings.len() * vals.len().max(1) > MAX_CALLS {
                        return Err(Error::program_limit(format!(
                            "the key columns' values make more than {MAX_CALLS} calls"
                        )));
                    }
                    bindings = bindings
                        .into_iter()
                        .flat_map(|b| {
                            vals.iter().map(move |v| {
                                let mut b = b.clone();
                                b.push((i, v.clone()));
                                b
                            })
                        })
                        .collect();
                }
                None if p.optional => {}
                None => {
                    return Err(Error::invalid_column_reference(format!(
                        "the tool {} needs a value for its key column {}",
                        t.tool.as_deref().unwrap_or(""),
                        p.column
                    ))
                    .with_hint(format!(
                        "bind it with = or IN in the WHERE clause: WHERE {} = …",
                        p.column
                    )));
                }
            }
        }
        let wanted: Vec<bool> = (0..cols.len())
            .map(|i| req.reads(i) || req.conjuncts.iter().any(|c| c.column() == i))
            .collect();
        let mut rows: Vec<Row> = Vec::new();
        let mut filter = Filtered::new(req);
        'calls: for (b, got) in self.calls(cx, o, &t, bindings)? {
            for item in got {
                let mut row = json_row(&item, cols, &wanted)?;
                if let Json::Object(_) = item {
                    for (p, v) in &b {
                        let c = keys[*p];
                        if item.get(&cols[c].name).is_none() {
                            row[c] = v.clone();
                        }
                    }
                }
                if filter.done() {
                    break 'calls;
                }
                if filter.keep(&row) {
                    rows.push(row);
                }
            }
        }
        Ok(Box::new(rows.into_iter().map(Ok)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_join_their_data_lines() {
        let s = ": hello\r\nevent: message\r\ndata: {\"a\":\r\ndata:  1}\r\n\r\nid: 2\ndata: x\n";
        assert_eq!(events(s), vec!["{\"a\":\n 1}".to_string(), "x".to_string()]);
    }

    #[test]
    fn results_become_items() {
        let r = Json::parse(r#"{"structuredContent": {"rows": [{"a": 1}, {"a": 2}]}}"#).unwrap();
        assert_eq!(result_items(r, Some("rows"), "u", "t").unwrap().len(), 2);
        let r = Json::parse(r#"{"content": [{"type": "text", "text": "[{\"a\": 1}]"}]}"#).unwrap();
        assert_eq!(result_items(r, None, "u", "t").unwrap().len(), 1);
        let r = Json::parse(
            r#"{"content": [{"type": "text", "text": "hi"}, {"type": "text", "text": "yo"}]}"#,
        )
        .unwrap();
        assert_eq!(result_items(r, None, "u", "t").unwrap().len(), 2);
        let r =
            Json::parse(r#"{"isError": true, "content": [{"type": "text", "text": "bad city"}]}"#)
                .unwrap();
        assert!(
            result_items(r, None, "u", "t")
                .unwrap_err()
                .message
                .contains("bad city")
        );
    }
}
