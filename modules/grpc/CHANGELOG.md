# Changelog

## Unreleased

## 0.1.4 — 2026-12-27 (preview)

- The table services are those of the tables in `public`; `Query` and
  `Subscribe` reach every schema, by the user's `search_path` (§M30 A3).
- Views of `public` (§M30 A9) have table services; `SCHEMA_SQL` lists
  them, `OLD_SCHEMA_SQL` is for a server from before 0.5.0.

## 0.1.3 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.2 — 2026-12-19 (preview)

- Built against nucleus 0.3.0 (its crates' requirements raised).

## 0.1.1 — 2026-12-17 (preview)

- Built against nucleus 0.2.0 (its crates' requirements raised).

## 0.1.0 — 2026-12-16 (preview)

- A call's session is given back to the connection (gh #28), its
  deadline's `statement_timeout` reset: the next call of the same login
  logs in on it again, every check made again.  A row by key 106.5 →
  91.6 µs, a table's `Get` 177 → 105.7 µs.

- A service per table, `nucleus.tables.v1` (nucleus PLAN.md §M16.6b P2):
  `Get`, `List`, `Insert`, `Update`, `Delete`, `Watch`, fields numbered
  as the columns; server reflection (`grpc.reflection.v1`, `v1alpha`);
  `describe` (files as `.proto` text and `FileDescriptorProto`) and
  `tables` (`SCHEMA_SQL`, `schema`, `build`, `file`) for
  `nucleus codegen proto`.
- gRPC (nucleus PLAN.md §M16.6b P1): the front end `grpc` (`--grpc`,
  `127.0.0.1:20040`) serving `nucleus.v1.Nucleus` over HTTP/2 —
  `Query` (a statement, its rows streamed in batches, its command tag)
  and `Subscribe` (a live query: its rows, then each commit's changes);
  the caller logged in by the call's metadata, errors as gRPC statuses
  by SQLSTATE, `grpc-timeout` as the statement's time limit; TLS with
  ALPN `h2`.  The definition in `proto/nucleus/v1/nucleus.proto`.
