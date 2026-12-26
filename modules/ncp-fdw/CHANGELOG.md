# Changelog

## Unreleased

- `IMPORT FOREIGN SCHEMA` of any schema of a server of 0.5.0 on, not
  `public` alone (§M30 A3).
- `IMPORT FOREIGN SCHEMA` imports views too (§M30 A9).

## 0.1.2 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.1 — 2026-12-19 (preview)

- A join's many keys sent to the other nucleus as a Bloom filter
  (`bloom_contains`), beside their range (PLAN.md §M24.5 Y9).

## 0.1.0 — 2026-12-17 (preview)

- The `nucleus` connector (`Nucleus`, PLAN.md §M24 X7): a table of
  another nucleus server as a foreign table, read over the nucleus
  protocol with `nucleus-client` — options `host`, `port`, `dbname`,
  `tls` (`off`, `on`, `no-verify`), `connect_timeout`, `fetch_size`,
  `user`, `secret`, `schema_name`, `table_name` / `table` (others
  refused); every conjunct and a `LIMIT` sent, the constants as bound
  parameters, a column of another remote type cast there; one
  `REPEATABLE READ READ ONLY` transaction a read, its rows in columnar
  batches read ahead by a thread of the read's own; every type crossing
  as itself (`convert`); `IMPORT FOREIGN SCHEMA` by `nc_catalog.columns`;
  the remote SQLSTATE kept; the address check for roles other than an
  administrator; every wait bounded.

