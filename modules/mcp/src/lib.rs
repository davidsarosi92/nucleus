// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: AGPL-3.0-only

//! A [Model Context Protocol](https://modelcontextprotocol.io) server for
//! nucleus (nucleus PLAN.md §M14.10): an AI model — through any MCP client
//! — lists and describes the tables (their comments too), samples rows,
//! runs read-only queries under a row and time limit, explains and lints
//! them, and, when allowed, writes.
//!
//! The protocol: JSON-RPC 2.0 over a line-delimited stream (MCP's stdio
//! transport), the tools, and the SQL they run; with the `http` feature,
//! MCP's Streamable HTTP transport too, as a service of the `web` front
//! end ([`http::Mcp`]).  The database is a
//! [`Database`] — the edition gives a local directory or a server.  A read
//! tool's SQL goes to the database marked read-only, which refuses
//! anything but reads (so `COMMIT; INSERT …` cannot slip out), and runs in
//! a `BEGIN READ ONLY` transaction rolled back after it.

use std::io::{self, BufRead, Write};

#[cfg(feature = "http")]
pub mod http;

use serde_json::{Value as Json, json};

/// What a statement gave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// Rows: column names and types, and cells as text (`None`: NULL).
    Rows {
        /// Column names.
        columns: Vec<String>,
        /// Their types, by name: `boolean`, `smallint`, `integer`,
        /// `bigint`, `real` and `double precision` become JSON booleans
        /// and numbers, `json` (and `jsonb`) the JSON itself; any other
        /// is a string (`numeric` too, exact).
        types: Vec<String>,
        /// The rows.
        rows: Vec<Vec<Option<String>>>,
    },
    /// A command's tag (`INSERT 0 1`, `CREATE TABLE`).
    Command(String),
}

/// A failed statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// SQLSTATE.
    pub code: String,
    /// The message.
    pub message: String,
    /// What to do about it.
    pub hint: Option<String>,
}

/// A database to serve: SQL text in, one answer per statement out (up to
/// the first failure).
pub trait Database {
    /// Runs `sql`.  With `read_only`, any statement in it that is not a
    /// read (a query, `EXPLAIN`, `SHOW`, `ANALYZE QUERY`) is refused before
    /// anything runs — `25006`, a failure of its own.
    fn run(&mut self, sql: &str, read_only: bool) -> Vec<Result<Answer, Failure>>;
}

/// What the server allows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// The `execute` tool (writes) is offered.
    pub allow_writes: bool,
    /// The memory tools — `remember`, `recall`, `forget`, `cite` — are offered
    /// (memory stores, PLAN.md §M14.24): an agent keeps memories without
    /// being given every write.
    pub memory: bool,
    /// The `forget_subject` tool is offered: `FORGET SUBJECT` (PLAN.md
    /// §M14.24 R2), an erasure an agent carries out on a person's request
    /// — irreversible, so asked for on its own.
    pub erasure: bool,
    /// The most rows a tool returns (the rest are counted, not sent).
    pub max_rows: usize,
    /// Each statement's time limit, in milliseconds (0: none).
    pub timeout_ms: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            allow_writes: false,
            memory: false,
            erasure: false,
            max_rows: 100,
            timeout_ms: 5000,
        }
    }
}

/// The protocol versions spoken, newest first.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "\
A nucleus database (SQL, PostgreSQL-like dialect; nucleus's own catalog is \
nc_catalog).  Start with list_tables (foreign tables are read from other \
sources — files, PostgreSQL, APIs — at each query), then describe_table for the ones you \
need: comments explain what tables and columns mean; summarize_table gives \
each column's range, distinct count, mean, quartiles and NULLs in one scan.  \
query runs read-only SQL (parameters as $1, $2 …); errors come with a hint (the name meant, the \
cast that would work).  explain shows a plan; lint lists what in a statement \
is likely slow or wrong.";

/// A cell as JSON, by its column's type.
fn cell(ty: Option<&String>, text: Option<String>) -> Json {
    let Some(text) = text else {
        return Json::Null;
    };
    match ty.map(String::as_str) {
        Some("boolean") => match text.as_str() {
            "t" | "true" => Json::Bool(true),
            "f" | "false" => Json::Bool(false),
            _ => Json::String(text),
        },
        Some("smallint" | "integer" | "bigint") => text
            .parse::<i64>()
            .map_or(Json::String(text.clone()), Json::from),
        Some("real" | "double precision") => text
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map_or(Json::String(text), Json::Number),
        Some("json" | "jsonb") => match serde_json::from_str::<Json>(&text) {
            Ok(j) if numbers_exact(&text) => j,
            _ => Json::String(text),
        },
        _ => Json::String(text),
    }
}

/// Whether every number in the JSON text `s` survives being read as a
/// JSON value here — an integer within 64 bits, or at most 15 significant
/// digits (what an `f64` keeps) —, so a document is sent as JSON only
/// where that changes nothing; else as its text.
fn numbers_exact(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                while i < b.len() && matches!(b[i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
                {
                    i += 1;
                }
                let token = &s[start..i];
                if token.parse::<i64>().is_err() && token.parse::<u64>().is_err() {
                    let mantissa = token.split(['e', 'E']).next().unwrap_or("");
                    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
                    let significant = digits.trim_start_matches('0').trim_end_matches('0');
                    if significant.len() > 15 {
                        return false;
                    }
                }
            }
            _ => i += 1,
        }
    }
    true
}

/// A row as JSON.
fn row(types: &[String], r: Vec<Option<String>>) -> Vec<Json> {
    r.into_iter()
        .enumerate()
        .map(|(i, c)| cell(types.get(i), c))
        .collect()
}

/// A SQL string literal.
fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// A SQL identifier, quoted.
fn ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// Not `0` where the database's catalog names schemas (from 0.5.0 on), and
/// no error where it does not: `owner` is then the outer query's.
const SCHEMAS: &str = "SELECT (SELECT count(*) FROM nc_catalog.schemas WHERE owner IS DISTINCT FROM '') \
     AS n FROM (SELECT '' AS owner) AS none";

/// How the catalog's names are read, a table's schema with it (`app.t`)
/// unless that is `public`.
#[derive(Clone, Copy)]
struct Names {
    /// Of a view of tables.
    name: &'static str,
    /// Of what has a `table_name`.
    table: &'static str,
    /// A foreign key's `referenced_table`.
    referenced: &'static str,
    /// Whether the server has views (they came with schemas).
    views: bool,
}

const PLAIN: Names = Names {
    name: "name",
    table: "table_name",
    referenced: "referenced_table",
    views: false,
};

const WITH_SCHEMAS: Names = Names {
    name: "(CASE schema_name WHEN 'public' THEN name ELSE schema_name || '.' || name END)",
    table: "(CASE schema_name WHEN 'public' THEN table_name \
            ELSE schema_name || '.' || table_name END)",
    referenced: "(CASE referenced_schema WHEN 'public' THEN referenced_table \
                 ELSE referenced_schema || '.' || referenced_table END)",
    views: true,
};

/// The answer to a message that is not JSON.
pub fn parse_error(e: &serde_json::Error) -> Json {
    error(Json::Null, -32700, &format!("parse error: {e}"))
}

/// The server's state.
pub struct Server<'a> {
    db: &'a mut dyn Database,
    options: Options,
    prepared: bool,
    /// Once asked for ([`Server::names`]).
    names: Option<Names>,
}

/// Why a tool call failed: the database's error, or the call's.
enum ToolError {
    Sql(Failure),
    Call(String),
}

impl From<Failure> for ToolError {
    fn from(f: Failure) -> Self {
        ToolError::Sql(f)
    }
}

type ToolResult = Result<Json, ToolError>;

impl<'a> Server<'a> {
    /// A server for `db`.
    pub fn new(db: &'a mut dyn Database, options: Options) -> Self {
        Self {
            db,
            options,
            prepared: false,
            names: None,
        }
    }

    /// Serves requests from `input` until it ends, answers to `output`.
    pub fn serve(&mut self, input: impl BufRead, mut output: impl Write) -> io::Result<()> {
        for line in input.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            if let Some(reply) = self.handle(&line) {
                writeln!(output, "{reply}")?;
                output.flush()?;
            }
        }
        Ok(())
    }

    /// One message in, its answer out (`None` for a notification).
    pub fn handle(&mut self, line: &str) -> Option<Json> {
        match serde_json::from_str(line) {
            Ok(msg) => self.handle_json(msg),
            Err(e) => Some(parse_error(&e)),
        }
    }

    /// [`handle`](Self::handle) for a message read already.
    pub fn handle_json(&mut self, msg: Json) -> Option<Json> {
        // A batch (2025-03-26): each in turn.
        if let Json::Array(items) = msg {
            let replies: Vec<Json> = items.iter().filter_map(|m| self.message(m)).collect();
            return (!replies.is_empty()).then_some(Json::Array(replies));
        }
        self.message(&msg)
    }

    fn message(&mut self, msg: &Json) -> Option<Json> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Json::as_str);
        let (Some(id), Some(method)) = (id, method) else {
            return None; // a notification, or a response to us
        };
        let params = msg.get("params").cloned().unwrap_or(Json::Null);
        Some(match method {
            "initialize" => {
                let asked = params.get("protocolVersion").and_then(Json::as_str);
                let version = asked
                    .filter(|v| PROTOCOL_VERSIONS.contains(v))
                    .unwrap_or(PROTOCOL_VERSIONS[0]);
                result(
                    id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": {
                            "tools": { "listChanged": false },
                            "resources": { "listChanged": false, "subscribe": false },
                        },
                        "serverInfo": {
                            "name": "nucleus",
                            "title": "nucleus database",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                        "instructions": INSTRUCTIONS,
                    }),
                )
            }
            "ping" => result(id, json!({})),
            "tools/list" => result(id, json!({ "tools": self.tools() })),
            "resources/list" => match self.resources() {
                Ok(list) => result(id, json!({ "resources": list })),
                Err(f) => error(id, -32603, &format!("{} ({})", f.message, f.code)),
            },
            "resources/templates/list" => result(
                id,
                json!({ "resourceTemplates": [
                    {
                        "uriTemplate": "nucleus://table/{name}",
                        "name": "table",
                        "description": "A table's or a foreign table's description, as describe_table gives it.",
                        "mimeType": "application/json",
                    },
                    {
                        "uriTemplate": "nucleus://server/{name}",
                        "name": "foreign server",
                        "description": "A foreign server: its connector and its foreign tables.",
                        "mimeType": "application/json",
                    },
                ] }),
            ),
            "resources/read" => {
                let uri = params.get("uri").and_then(Json::as_str).unwrap_or("");
                match self.read_resource(uri) {
                    Ok(v) => result(
                        id,
                        json!({ "contents": [{
                            "uri": uri,
                            "mimeType": "application/json",
                            "text": v.to_string(),
                        }] }),
                    ),
                    Err(ToolError::Call(why)) => error(id, -32002, &why),
                    Err(ToolError::Sql(f)) => {
                        error(id, -32603, &format!("{} ({})", f.message, f.code))
                    }
                }
            }
            "tools/call" => {
                let name = params.get("name").and_then(Json::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                if !self.tools().iter().any(|t| t["name"] == name) {
                    return Some(error(id, -32602, &format!("unknown tool: {name}")));
                }
                match self.call(name, &args) {
                    Ok(v) => result(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": v.to_string() }],
                            "structuredContent": v,
                            "isError": false,
                        }),
                    ),
                    Err(e) => {
                        let text = match e {
                            ToolError::Sql(f) => {
                                let mut t = format!("ERROR: {} ({})", f.message, f.code);
                                if let Some(h) = f.hint {
                                    t.push_str(&format!("\nHINT: {h}"));
                                }
                                t
                            }
                            ToolError::Call(why) => why,
                        };
                        result(
                            id,
                            json!({
                                "content": [{ "type": "text", "text": text }],
                                "isError": true,
                            }),
                        )
                    }
                }
            }
            other => error(id, -32601, &format!("method not found: {other}")),
        })
    }

    /// The tools offered.
    pub fn tools(&self) -> Vec<Json> {
        let read_only = json!({ "readOnlyHint": true, "openWorldHint": false });
        let mut tools = vec![
            json!({
                "name": "list_tables",
                "title": "List tables",
                "description": "The tables: name, comment (what it holds), and the row count when analyzed.",
                "inputSchema": { "type": "object", "properties": {} },
                "annotations": read_only,
            }),
            json!({
                "name": "describe_table",
                "title": "Describe a table",
                "description": "A table's columns (type, nullable, default, comment), primary key, indexes, foreign keys and the tables referencing it.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "table": { "type": "string", "description": "The table's name." } },
                    "required": ["table"],
                },
                "annotations": read_only,
            }),
            json!({
                "name": "sample_rows",
                "title": "Sample rows",
                "description": "A few rows of a table, to see what its values look like.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "table": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "description": "How many (default 5)." },
                    },
                    "required": ["table"],
                },
                "annotations": read_only,
            }),
            json!({
                "name": "summarize_table",
                "title": "Summarize a table",
                "description": "One row per column of a table: type, min, max, approximate distinct count, mean, standard deviation, quartiles (approximate), row count and the percentage of NULLs — from one scan (SUMMARIZE). The first look at data you have not seen.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "table": { "type": "string", "description": "The table's name." } },
                    "required": ["table"],
                },
                "annotations": read_only,
            }),
            json!({
                "name": "query",
                "title": "Run a read-only query",
                "description": format!(
                    "Runs SQL in a read-only transaction (nothing it does is kept) and returns the rows, at most {} (more are counted); each statement may take {} ms. Parameters as $1, $2 … with params.",
                    self.options.max_rows, self.options.timeout_ms
                ),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "sql": { "type": "string" },
                        "params": {
                            "type": "array",
                            "description": "Values for $1, $2 …: strings, numbers, booleans or null.",
                        },
                    },
                    "required": ["sql"],
                },
                "annotations": read_only,
            }),
            json!({
                "name": "explain",
                "title": "Explain a query",
                "description": "The query's plan; with analyze, run (read-only) with every step's actual rows and time beside the estimates.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "sql": { "type": "string" },
                        "analyze": { "type": "boolean" },
                    },
                    "required": ["sql"],
                },
                "annotations": read_only,
            }),
            json!({
                "name": "lint",
                "title": "Lint a statement",
                "description": "What in a query, UPDATE or DELETE is likely slow or wrong (full scans an index would serve, missing foreign key indexes, cartesian products, NOT IN over NULLs …), each with its fix. The statement is not run.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "sql": { "type": "string" } },
                    "required": ["sql"],
                },
                "annotations": read_only,
            }),
        ];
        if self.options.memory {
            let store = json!({ "type": "string", "description": "The memory store (CREATE MEMORY STORE)." });
            let subject = json!({ "type": "string", "description": "Whose memory: a user, an agent, a project." });
            tools.push(json!({
                "name": "remember",
                "title": "Remember",
                "description": "Keeps a memory: merged into a current memory of the same subject with the same or nearly the same text (seen once more), else added. When it contradicts a memory, pass that memory's id as replaces: the old one is closed (kept as history), not deleted. Returns the memory's id and what was done (inserted, merged, replaced).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "store": store,
                        "subject": subject,
                        "content": { "type": "string", "description": "The memory, one fact in a sentence." },
                        "kind": { "type": "string", "description": "fact (default), preference, episode … any word." },
                        "confidence": { "type": "number", "minimum": 0, "maximum": 1 },
                        "expires_in": { "type": "string", "description": "An interval after which it is forgotten: '7 days', '2 hours'." },
                        "source": { "type": "string", "description": "Where it came from." },
                        "replaces": { "type": "string", "description": "The id of the memory this one replaces." },
                    },
                    "required": ["store", "subject", "content"],
                },
                "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
            }));
            tools.push(json!({
                "name": "recall",
                "title": "Recall",
                "description": "The subject's current memories most relevant to a question or topic (full-text and semantic search fused), best first: id, kind, content, confidence, how often seen, since when valid, source, score, and as_of — the commit read: cite a memory by its id and as_of (SELECT … FROM store AS OF COMMIT as_of WHERE id = … reads it again).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "store": store,
                        "subject": subject,
                        "query": { "type": "string", "description": "A question or a topic, in plain words." },
                        "k": { "type": "integer", "minimum": 1, "description": "How many (default 10)." },
                    },
                    "required": ["store", "subject", "query"],
                },
                "annotations": read_only,
            }));
            tools.push(json!({
                "name": "forget",
                "title": "Forget",
                "description": "Deletes a memory by its id (to correct one, remember the new fact with replaces instead: the old one stays as history).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "store": store,
                        "id": { "type": "string" },
                    },
                    "required": ["store", "id"],
                },
                "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false },
            }));
            tools.push(json!({
                "name": "cite",
                "title": "Read cited memories again",
                "description": "The memories with these ids as they were at the commit a citation names (recall's as_of): what was cited, however they changed or were closed since — content, kind, confidence, since when and until when valid, source. The history must reach that far back (the server's --history); otherwise the commit is too old (72000).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "store": store,
                        "ids": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                        "as_of": { "type": "integer", "minimum": 1, "description": "The commit recall returned as as_of." },
                    },
                    "required": ["store", "ids", "as_of"],
                },
                "annotations": read_only,
            }));
        }
        if self.options.erasure {
            tools.push(json!({
                "name": "forget_subject",
                "title": "Erase a person's data",
                "description": "Erases every row of a subject — a user, a customer — from every table whose columns say whose a row is (memory stores, and tables marked by ALTER TABLE … SET SUBJECT): all of them or none, then scrubs the files and searches them. Irreversible: only for a request to be forgotten. Returns the erasure record's number (nc_catalog.erasures), the rows deleted, whether the scrub ran through, and the places the search still found a value in (0 is the proof).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "subject": { "type": "string", "description": "Whose data: the value the subject columns hold." },
                    },
                    "required": ["subject"],
                },
                "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false },
            }));
        }
        if self.options.allow_writes {
            tools.push(json!({
                "name": "execute",
                "title": "Run SQL that writes",
                "description": "Runs SQL — INSERT, UPDATE, DELETE, CREATE … — and keeps what it does. Returns each statement's result.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "sql": { "type": "string" } },
                    "required": ["sql"],
                },
                "annotations": { "readOnlyHint": false, "destructiveHint": true, "openWorldHint": false },
            }));
        }
        tools
    }

    /// Runs `sql`; its answers, or the first failure.
    fn run(&mut self, sql: &str) -> Result<Vec<Answer>, Failure> {
        self.db.run(sql, false).into_iter().collect()
    }

    /// Runs `sql` in a read-only transaction, rolled back after.
    fn read_only(&mut self, sql: &str) -> Result<Vec<Answer>, Failure> {
        if !self.prepared {
            if self.options.timeout_ms > 0 {
                self.run(&format!(
                    "SET statement_timeout = {}",
                    literal(&format!("{}ms", self.options.timeout_ms))
                ))?;
            }
            self.prepared = true;
        }
        self.run("BEGIN READ ONLY")?;
        let r = self.db.run(sql, true).into_iter().collect();
        let _ = self.run("ROLLBACK");
        r
    }

    /// The rows of one query, as JSON: columns, rows (at most `max_rows`),
    /// and how many there were.
    fn rows(&self, answers: Vec<Answer>) -> Json {
        let shown = |columns: Vec<String>, types: Vec<String>, rows: Vec<Vec<Option<String>>>| {
            let total = rows.len();
            let rows: Vec<Json> = rows
                .into_iter()
                .take(self.options.max_rows)
                .map(|r| Json::Array(row(&types, r)))
                .collect();
            json!({
                "columns": columns,
                "rows": rows,
                "row_count": total,
                "truncated": total > self.options.max_rows,
            })
        };
        let mut results: Vec<Json> = answers
            .into_iter()
            .map(|a| match a {
                Answer::Rows {
                    columns,
                    types,
                    rows,
                } => shown(columns, types, rows),
                Answer::Command(tag) => json!({ "command": tag }),
            })
            .collect();
        match results.len() {
            1 => results.remove(0),
            _ => json!({ "results": results }),
        }
    }

    /// One query's rows as objects (column → value).
    fn objects(&mut self, sql: &str) -> Result<Vec<serde_json::Map<String, Json>>, Failure> {
        let answers = self.read_only(sql)?;
        Ok(objects(answers))
    }

    /// How this database's catalog names tables.
    fn names(&mut self) -> Result<Names, Failure> {
        if let Some(n) = self.names {
            return Ok(n);
        }
        let found = self.objects(SCHEMAS)?;
        let none = found
            .first()
            .and_then(|o| o.get("n"))
            .is_none_or(|n| n.as_i64() == Some(0) || n.as_str() == Some("0"));
        let n = if none { PLAIN } else { WITH_SCHEMAS };
        self.names = Some(n);
        Ok(n)
    }

    /// The table a tool was given (`t`, or `schema.t`), for a statement.
    fn table_ref(&mut self, table: &str) -> Result<String, Failure> {
        let Some((schema, name)) = table.split_once('.') else {
            return Ok(ident(table));
        };
        // (A name may have a dot of its own.)
        let named = self.names()?.name;
        let own = self.objects(&format!(
            "SELECT name FROM nc_catalog.tables WHERE {named} = name AND name = {}",
            literal(table)
        ))?;
        Ok(if own.is_empty() {
            format!("{}.{}", ident(schema), ident(name))
        } else {
            ident(table)
        })
    }

    /// A view's description: its columns and its query.
    fn view(&mut self, view: &str) -> Result<Option<Json>, Failure> {
        let names = self.names()?;
        if !names.views {
            return Ok(None);
        }
        let v = literal(view);
        let name = names.name;
        let mut found = self.objects(&format!(
            "SELECT {name} AS name, comment, owner, definition, reads FROM nc_catalog.views \
             WHERE {name} = {v}"
        ))?;
        if found.is_empty() {
            return Ok(None);
        }
        let mut d = found.remove(0);
        d.insert("view".into(), Json::Bool(true));
        d.insert(
            "columns".into(),
            Json::from(self.objects(&format!(
                "SELECT name, type FROM nc_catalog.view_columns \
                 WHERE (CASE schema_name WHEN 'public' THEN view_name \
                 ELSE schema_name || '.' || view_name END) = {v} ORDER BY position"
            ))?),
        );
        Ok(Some(Json::Object(d)))
    }

    /// The views, if the server has them.
    fn views(&mut self) -> Result<Vec<serde_json::Map<String, Json>>, Failure> {
        let names = self.names()?;
        if !names.views {
            return Ok(Vec::new());
        }
        self.objects(&format!(
            "SELECT {} AS name, comment FROM nc_catalog.views ORDER BY 1",
            names.name
        ))
    }

    /// A foreign table's description (PLAN.md §M24 X11): its server, its
    /// connector, its columns — read where it is, at a query's cost.
    fn foreign_table(&mut self, table: &str) -> Result<Option<Json>, Failure> {
        let t = literal(table);
        let Names {
            name, table: of, ..
        } = self.names()?;
        let mut found = self.objects(&format!(
            "SELECT {name} AS name, server, wrapper, owner FROM nc_catalog.foreign_tables \
             WHERE {name} = {t}"
        ))?;
        if found.is_empty() {
            return Ok(None);
        }
        let mut d = found.remove(0);
        d.insert("foreign".into(), Json::Bool(true));
        d.insert(
            "columns".into(),
            Json::from(self.objects(&format!(
                "SELECT name, type, nullable FROM nc_catalog.foreign_columns \
                 WHERE {of} = {t} ORDER BY position"
            ))?),
        );
        Ok(Some(Json::Object(d)))
    }

    /// The resources: each table, foreign table and foreign server
    /// (MCP's `resources/list`), so a client can show an agent the
    /// sources there are before it asks a question.
    pub fn resources(&mut self) -> Result<Vec<Json>, Failure> {
        let text = |o: &serde_json::Map<String, Json>, k: &str| {
            o.get(k).and_then(Json::as_str).unwrap_or("").to_string()
        };
        let mut out = Vec::new();
        let named = self.names()?.name;
        for t in self.objects(&format!(
            "SELECT {named} AS name, comment FROM nc_catalog.tables ORDER BY 1"
        ))? {
            let name = text(&t, "name");
            let comment = text(&t, "comment");
            out.push(json!({
                "uri": format!("nucleus://table/{}", uri_part(&name)),
                "name": name,
                "description": if comment.is_empty() { "A table.".to_string() } else { comment },
                "mimeType": "application/json",
            }));
        }
        for v in self.views()? {
            let name = text(&v, "name");
            let comment = text(&v, "comment");
            out.push(json!({
                "uri": format!("nucleus://table/{}", uri_part(&name)),
                "name": name,
                "description": if comment.is_empty() { "A view.".to_string() } else { comment },
                "mimeType": "application/json",
            }));
        }
        for t in self.objects(&format!(
            "SELECT {named} AS name, server, wrapper FROM nc_catalog.foreign_tables ORDER BY 1"
        ))? {
            let name = text(&t, "name");
            out.push(json!({
                "uri": format!("nucleus://table/{}", uri_part(&name)),
                "name": name,
                "description": format!(
                    "A foreign table: rows read from server {} ({}) at each query.",
                    text(&t, "server"),
                    text(&t, "wrapper")
                ),
                "mimeType": "application/json",
            }));
        }
        for sv in
            self.objects("SELECT name, wrapper FROM nc_catalog.foreign_servers ORDER BY name")?
        {
            let name = text(&sv, "name");
            out.push(json!({
                "uri": format!("nucleus://server/{}", uri_part(&name)),
                "name": name,
                "description": format!("A foreign server ({}).", text(&sv, "wrapper")),
                "mimeType": "application/json",
            }));
        }
        Ok(out)
    }

    fn read_resource(&mut self, uri: &str) -> ToolResult {
        if let Some(name) = uri.strip_prefix("nucleus://table/") {
            let name = uri_decode(name)
                .ok_or_else(|| ToolError::Call(format!("not a resource: {uri}")))?;
            return self.call("describe_table", &json!({ "table": name }));
        }
        if let Some(name) = uri.strip_prefix("nucleus://server/") {
            let name = uri_decode(name)
                .ok_or_else(|| ToolError::Call(format!("not a resource: {uri}")))?;
            let n = literal(&name);
            let mut found = self.objects(&format!(
                "SELECT name, wrapper, owner FROM nc_catalog.foreign_servers WHERE name = {n}"
            ))?;
            if found.is_empty() {
                return Err(ToolError::Call(format!("no foreign server named {name}")));
            }
            let mut d = found.remove(0);
            let named = self.names()?.name;
            d.insert(
                "tables".into(),
                Json::from(self.objects(&format!(
                    "SELECT {named} AS name, columns FROM nc_catalog.foreign_tables \
                     WHERE server = {n} ORDER BY 1"
                ))?),
            );
            return Ok(Json::Object(d));
        }
        Err(ToolError::Call(format!("not a resource: {uri}")))
    }
}

/// A name as a URI's path segment (RFC 3986: unreserved bytes kept, the
/// rest percent-encoded).
fn uri_part(s: &str) -> String {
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

fn uri_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Answers' rows as objects (column → value).
fn objects(answers: Vec<Answer>) -> Vec<serde_json::Map<String, Json>> {
    {
        let mut out = Vec::new();
        for a in answers {
            if let Answer::Rows {
                columns,
                types,
                rows,
            } = a
            {
                for r in rows {
                    out.push(columns.iter().cloned().zip(row(&types, r)).collect());
                }
            }
        }
        out
    }
}

impl Server<'_> {
    fn call(&mut self, name: &str, args: &Json) -> ToolResult {
        let text = |key: &str| -> Result<String, ToolError> {
            args.get(key)
                .and_then(Json::as_str)
                .map(str::to_string)
                .ok_or_else(|| ToolError::Call(format!("{name} needs \"{key}\" (a string)")))
        };
        match name {
            "list_tables" => {
                let named = self.names()?.name;
                Ok(json!({
                    "tables": self.objects(&format!(
                        "SELECT {named} AS name, comment, analyzed_rows AS rows \
                         FROM nc_catalog.tables ORDER BY 1"
                    ))?,
                    "views": self.views()?,
                    "foreign_tables": self.objects(&format!(
                        "SELECT {named} AS name, server, wrapper, columns \
                         FROM nc_catalog.foreign_tables ORDER BY 1"
                    ))?,
                }))
            }
            "describe_table" => {
                let table = text("table")?;
                let t = literal(&table);
                let Names {
                    name: named,
                    table: of,
                    referenced,
                    ..
                } = self.names()?;
                let mut found = self.objects(&format!(
                    "SELECT {named} AS name, comment, analyzed_rows AS rows, primary_key, owner, \
                     row_security FROM nc_catalog.tables WHERE {named} = {t}"
                ))?;
                if found.is_empty() {
                    if let Some(f) = self.foreign_table(&table)? {
                        return Ok(f);
                    }
                    if let Some(v) = self.view(&table)? {
                        return Ok(v);
                    }
                    // The database's own error, with its hint (the name meant).
                    let target = self.table_ref(&table)?;
                    self.read_only(&format!("SELECT * FROM {target} LIMIT 0"))?;
                    return Err(ToolError::Call(format!("no table named {table}")));
                }
                let mut d = found.remove(0);
                d.insert(
                    "columns".into(),
                    Json::from(self.objects(&format!(
                        "SELECT name, type, nullable, default_expr AS \"default\", comment \
                         FROM nc_catalog.columns WHERE {of} = {t} ORDER BY position"
                    ))?),
                );
                d.insert(
                    "indexes".into(),
                    Json::from(self.objects(&format!(
                        "SELECT name, columns, is_unique AS \"unique\", is_primary AS \"primary\" \
                         FROM nc_catalog.indexes WHERE {of} = {t} ORDER BY index_id"
                    ))?),
                );
                d.insert(
                    "foreign_keys".into(),
                    Json::from(self.objects(&format!(
                        "SELECT name, columns, {referenced} AS referenced_table, referenced_columns, on_delete, on_update \
                         FROM nc_catalog.foreign_keys WHERE {of} = {t} ORDER BY name"
                    ))?),
                );
                d.insert(
                    "referenced_by".into(),
                    Json::from(self.objects(&format!(
                        "SELECT {of} AS table_name, name, columns FROM nc_catalog.foreign_keys \
                         WHERE {referenced} = {t} ORDER BY 1, name"
                    ))?),
                );
                Ok(Json::Object(d))
            }
            "sample_rows" => {
                let table = text("table")?;
                let limit = args.get("limit").and_then(Json::as_u64).unwrap_or(5);
                let limit = limit.clamp(1, self.options.max_rows as u64);
                let target = self.table_ref(&table)?;
                let answers = self.read_only(&format!("SELECT * FROM {target} LIMIT {limit}"))?;
                Ok(self.rows(answers))
            }
            "summarize_table" => {
                let table = text("table")?;
                let target = self.table_ref(&table)?;
                Ok(json!({ "columns": self.objects(&format!("SUMMARIZE {target}"))? }))
            }
            "query" => {
                let sql = text("sql")?;
                let sql = match args.get("params") {
                    None | Some(Json::Null) => sql,
                    Some(Json::Array(ps)) => bind(&sql, ps).map_err(ToolError::Call)?,
                    Some(_) => return Err(ToolError::Call("params is an array".into())),
                };
                let answers = self.read_only(&sql)?;
                Ok(self.rows(answers))
            }
            "explain" => {
                let sql = text("sql")?;
                let analyze = args.get("analyze").and_then(Json::as_bool).unwrap_or(false);
                let answers = self.read_only(&format!(
                    "EXPLAIN {}{sql}",
                    if analyze { "ANALYZE " } else { "" }
                ))?;
                let lines: Vec<Json> = answers
                    .into_iter()
                    .flat_map(|a| match a {
                        Answer::Rows { rows, .. } => rows,
                        Answer::Command(_) => Vec::new(),
                    })
                    .filter_map(|r| r.into_iter().next().flatten())
                    .map(Json::String)
                    .collect();
                Ok(json!({ "plan": lines }))
            }
            "lint" => {
                let sql = text("sql")?;
                Ok(json!({
                    "findings": self.objects(&format!("ANALYZE QUERY {}", sql.trim().trim_end_matches(';')))?,
                }))
            }
            "execute" if self.options.allow_writes => {
                let sql = text("sql")?;
                let answers = self.run(&sql)?;
                Ok(self.rows(answers))
            }
            "remember" if self.options.memory => {
                let mut sql = format!(
                    "REMEMBER {} FOR {} IN {}",
                    literal(&text("content")?),
                    literal(&text("subject")?),
                    self.table_ref(&text("store")?)?
                );
                let opt = |key: &str| args.get(key).and_then(Json::as_str).map(literal);
                if let Some(k) = opt("kind") {
                    sql += &format!(" AS {k}");
                }
                if let Some(c) = args.get("confidence").and_then(Json::as_f64) {
                    sql += &format!(" CONFIDENCE {c}");
                }
                if let Some(e) = opt("expires_in") {
                    sql += &format!(" EXPIRES now() + CAST({e} AS interval)");
                }
                if let Some(s) = opt("source") {
                    sql += &format!(" SOURCE {s}");
                }
                if let Some(r) = opt("replaces") {
                    sql += &format!(" REPLACING {r}");
                }
                let mut done = objects(self.run(&sql)?);
                Ok(done.pop().map(Json::Object).unwrap_or(Json::Null))
            }
            "recall" if self.options.memory => {
                let k = args.get("k").and_then(Json::as_u64).unwrap_or(10);
                let k = k.clamp(1, self.options.max_rows as u64);
                Ok(json!({
                    "memories": self.objects(&format!(
                        "SELECT id, kind, content, confidence, seen, valid_from, source, score, as_of \
                         FROM recall({}, {}, {}, {k})",
                        literal(&text("store")?),
                        literal(&text("subject")?),
                        literal(&text("query")?),
                    ))?,
                }))
            }
            "forget" if self.options.memory => {
                let store = self.table_ref(&text("store")?)?;
                let answers = self.run(&format!(
                    "DELETE FROM {store} WHERE id = {}",
                    literal(&text("id")?)
                ))?;
                let forgotten = match answers.first() {
                    Some(Answer::Command(tag)) => tag
                        .rsplit(' ')
                        .next()
                        .and_then(|n| n.parse::<u64>().ok())
                        .unwrap_or(0),
                    _ => 0,
                };
                Ok(json!({ "forgotten": forgotten }))
            }
            "cite" if self.options.memory => {
                let ids: Vec<String> = args
                    .get("ids")
                    .and_then(Json::as_array)
                    .map(|a| a.iter().filter_map(Json::as_str).map(literal).collect())
                    .unwrap_or_default();
                if ids.is_empty() || ids.len() > self.options.max_rows {
                    return Err(ToolError::Call(format!(
                        "ids: 1 to {} memory ids",
                        self.options.max_rows
                    )));
                }
                let store = self.table_ref(&text("store")?)?;
                let as_of = args
                    .get("as_of")
                    .and_then(Json::as_u64)
                    .filter(|&n| n > 0)
                    .ok_or_else(|| ToolError::Call("as_of: the commit recall returned".into()))?;
                Ok(json!({
                    "memories": self.objects(&format!(
                        "SELECT id, kind, content, confidence, valid_from, valid_to, source \
                         FROM {store} AS OF COMMIT {as_of} WHERE CAST(id AS text) IN ({}) ORDER BY id",
                        ids.join(", "),
                    ))?,
                }))
            }
            "forget_subject" if self.options.erasure => {
                let mut done =
                    objects(self.run(&format!("FORGET SUBJECT {}", literal(&text("subject")?)))?);
                Ok(done.pop().map(Json::Object).unwrap_or(Json::Null))
            }
            other => Err(ToolError::Call(format!("unknown tool: {other}"))),
        }
    }
}

/// `sql` with `$n` replaced by `params[n-1]` as SQL literals (strings
/// quoted, numbers and booleans as they are, null as NULL) — the
/// statement's text, as the database sees literals.
fn bind(sql: &str, params: &[Json]) -> Result<String, String> {
    let lit = |p: &Json| -> Result<String, String> {
        Ok(match p {
            Json::Null => "NULL".into(),
            Json::Bool(b) => b.to_string(),
            Json::Number(n) => n.to_string(),
            Json::String(s) => literal(s),
            other => {
                return Err(format!(
                    "a parameter is a string, number, boolean or null, not {other}"
                ));
            }
        })
    };
    let mut out = String::new();
    let mut chars = sql.char_indices().peekable();
    // Outside string literals and quoted names only.
    let mut quote: Option<char> = None;
    while let Some((_, c)) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => {
                quote = None;
                out.push(c);
            }
            (Some(_), c) => out.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                out.push(c);
            }
            (None, '$') if chars.peek().is_some_and(|(_, d)| d.is_ascii_digit()) => {
                let mut n = String::new();
                while let Some((_, d)) = chars.peek().filter(|(_, d)| d.is_ascii_digit()) {
                    n.push(*d);
                    chars.next();
                }
                let i: usize = n.parse().map_err(|_| format!("bad parameter ${n}"))?;
                let p = params
                    .get(i.wrapping_sub(1))
                    .ok_or_else(|| format!("${i} has no value in params"))?;
                out.push_str(&lit(p)?);
            }
            (None, c) => out.push(c),
        }
    }
    Ok(out)
}

fn result(id: Json, result: Json) -> Json {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error(id: Json, code: i64, message: &str) -> Json {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameters_become_literals() {
        assert_eq!(
            bind(
                "SELECT * FROM t WHERE a = $1 AND b = $2 AND c = '$1'",
                &[json!("it's"), json!(3)]
            )
            .unwrap(),
            "SELECT * FROM t WHERE a = 'it''s' AND b = 3 AND c = '$1'"
        );
        assert_eq!(
            bind("SELECT $1, $2", &[json!(null), json!(true)]).unwrap(),
            "SELECT NULL, true"
        );
        assert!(bind("SELECT $3", &[json!(1)]).is_err());
        assert!(bind("SELECT $1", &[json!([1])]).is_err());
    }

    #[test]
    fn json_cells_are_json() {
        let ty = Some("json".to_string());
        let c = |t: &str| cell(ty.as_ref(), Some(t.into()));
        assert_eq!(
            c(r#"{"a": [1, 2.5, "x\"1e99999"], "b": null}"#),
            json!({"a": [1, 2.5, "x\"1e99999"], "b": null})
        );
        assert_eq!(c("18446744073709551615"), json!(18446744073709551615u64));
        // A number a JSON value here would change: the text instead.
        assert_eq!(c("[0.12345678901234567]"), json!("[0.12345678901234567]"));
        assert_eq!(c("1e400"), json!("1e400"));
        assert_eq!(c("100000000000000000000000000000"), json!(1e29));
        assert_eq!(cell(Some(&"text".into()), Some("{}".into())), json!("{}"));
    }
}
