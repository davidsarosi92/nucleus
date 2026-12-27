# Changelog

## Unreleased

## 0.1.4 — 2026-12-27 (preview)

- Tables in another schema than `public` are listed, described, sampled
  and summarized as `schema.table` (§M30 A3).
- Views (§M30 A9): `list_tables` has `views`, `describe_table` describes
  one, and each is a resource; from a server from 0.5.0.

## 0.1.3 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.2 — 2026-12-19 (preview)

- Built against nucleus 0.3.0 (its crates' requirements raised).

## 0.1.1 — 2026-12-17 (preview)

- Foreign tables (§M24) in `list_tables` and `describe_table`; tables,
  foreign tables and foreign servers as MCP resources
  (`resources/list`, `resources/read`, `resources/templates/list`).
- Built against nucleus 0.2.0.

## 0.1.0 — 2026-12-16 (preview)

- MCP over HTTP (nucleus PLAN.md §M16.6b, D19): the `http` feature's
  `http::Mcp`, MCP's Streamable HTTP transport as a service of the `web`
  front end at `/mcp` — JSON answers, `202` for notifications, no
  session, `GET` `405`, the `Origin` checked (`allow_origin`), the
  protocol version checked; the tools over the caller's session.
  `Server::handle_json` (a message parsed already) and `parse_error`.

- `json` cells are JSON (nucleus PLAN.md §M14.15 J5): a document comes
  back as the object or array it is, not its text — as its text only
  where a number in it would lose digits.

- `cite` with `Options::memory` (nucleus PLAN.md §M14.24 R7): memories by
  id as they were at a citation's commit (`AS OF COMMIT`); and
  `forget_subject` with `Options::erasure` — `FORGET SUBJECT`, asked for
  on its own.

- `recall` answers carry `as_of`, the commit read (nucleus PLAN.md §M14.24
  R5): an agent cites a memory by its id and `as_of`.

- Memory tools (nucleus PLAN.md §M14.24 R1): `remember`, `recall` and
  `forget` over memory stores, with `Options::memory` — independent of
  `allow_writes`.  A tool not offered is refused as unknown.

- `summarize_table` (nucleus PLAN.md §M14.27 S8b): `SUMMARIZE` of a
  table, one row a column.
- First version (nucleus PLAN.md §M14.10): `Server` over a `Database` —
  `list_tables`, `describe_table`, `sample_rows`, `query`, `explain`,
  `lint`, and `execute` when writes are allowed; reads refused if not
  reads and run read-only, with a row and a time limit; typed JSON
  results; errors with their hint.
