# nucleus-mcp

A [Model Context Protocol](https://modelcontextprotocol.io) server for
[nucleus](https://github.com/davidsarosi92/nucleus): an AI model, through
any MCP client (an assistant, an IDE), picks up a database in seconds —
lists and describes its tables (with their comments, `COMMENT ON`), samples
rows, runs read-only queries, explains and lints them, and, when allowed,
writes (nucleus PLAN.md §M14.10).

The protocol — JSON-RPC 2.0 over a line-delimited stream (MCP's stdio
transport; protocol versions 2025-06-18, 2025-03-26 and 2024-11-05) — with
the database behind a trait, `Database`, which runs SQL text.  The `nucleus`
edition gives it a local directory or a server: `nucleus mcp`.

With the `http` feature, MCP's Streamable HTTP transport too:
`http::Mcp`, a service of the `web` front end at `/mcp`
(`nucleus server --web`), for remote clients.  Each `POST` of JSON-RPC
logs in as the web front end's other services do (`Basic` or `Bearer`,
`?database=`, the database's roles and privileges) and is answered as
JSON (notifications only: `202`); no MCP session is kept and no stream
opened (`GET` is `405`).  A browser page's `Origin` is taken from the
loopback and from those `Mcp::allow_origin` names (`--mcp-origin`), else
`403`; an unknown `MCP-Protocol-Version` is `400`.  The server's
`--mcp-allow-writes`, `--mcp-memory` and `--mcp-allow-erasure` offer the
tools below that need them.

| Tool | Does |
|------|------|
| `list_tables` | the tables: name, comment, analyzed row count |
| `describe_table` | columns (type, nullable, default, comment), primary key, indexes, foreign keys, referencing tables |
| `sample_rows` | a few rows of a table |
| `summarize_table` | one row a column: type, min, max, approximate distinct count, mean, deviation, quartiles, count, `NULL` share (`SUMMARIZE`) |
| `query` | read-only SQL, `$1`… from `params`; rows (at most `max_rows`, the rest counted) |
| `explain` | the plan; with `analyze`, run (read-only) with actual rows and times |
| `lint` | what in a statement is likely slow or wrong, with the fix (`ANALYZE QUERY`) |
| `execute` | SQL that writes — only with `Options::allow_writes` |
| `remember` | keeps a memory in a memory store (`REMEMBER`): merged into a near-identical one of the subject or added; `replaces` closes an old one — only with `Options::memory` |
| `recall` | a subject's current memories most relevant to a query, text and vector search fused, each with `as_of` (the commit read: a citation is an id and its `as_of`) (read-only) — only with `Options::memory` |
| `forget` | deletes a memory by id — only with `Options::memory` |
| `cite` | memories by id as they were at the commit a citation names (`AS OF COMMIT as_of`; read-only) — only with `Options::memory` |
| `forget_subject` | erases a subject's rows from every table with subject columns (`FORGET SUBJECT`): its erasure, rows, whether scrubbed, what the search found — only with `Options::erasure` |

Reads are safe: their SQL goes to the database marked read-only — the
`Database` refuses anything but reads before it runs (`nucleus mcp` checks
every statement with nucleus's parser), so `COMMIT; DELETE …` cannot slip
out — and runs in a `BEGIN READ ONLY` transaction rolled back after it,
each statement within `statement_timeout`.  Errors come back as the tool's
(`isError`), with nucleus's hint: `HINT: Perhaps you meant column
"email".`  Results are JSON (`structuredContent`, and the same as text):
booleans and integers as JSON's, `numeric` as a string, a `json` column's
value as the JSON itself (as its text only where a number in it has more
digits than a JSON reader's 64-bit float keeps).

```rust
let mut db = MyDatabase::new();   // impl nucleus_mcp::Database
let mut server = nucleus_mcp::Server::new(&mut db, nucleus_mcp::Options::default());
server.serve(std::io::stdin().lock(), std::io::stdout().lock())?;
```

A client's configuration, for a local database:

```json
{ "mcpServers": { "nucleus": { "command": "nucleus", "args": ["mcp", "/path/to/db"] } } }
```

Tests: `tests/server.rs` against a database of its own; the edition's
`tests/cli.rs` runs `nucleus mcp` end to end.
