# Changelog

## Unreleased

## 0.2.1 — 2026-12-28 (preview)

- A test that failed by its own timing (the probe server answered before it
  had read); the connector is 0.2.0's.

## 0.2.0 — 2026-12-27 (preview)

- `IMPORT FOREIGN SCHEMA` of any schema of a server of 0.5.0 on, not
  `public` alone (§M30 A3).
- `IMPORT FOREIGN SCHEMA` imports views too (§M30 A9).
- **Changed:** what goes to another nucleus is encrypted, or not sent
  (§M30 A13): `tls` is `on` unless given, TLS 1.3 alone, the login bound to
  the connection; `off` is for loopback alone.  New options `tls_ca` and
  `tls_pin`; `tls 'no-verify'` is gone.  `Nucleus::new` takes what makes a
  checked TLS (`MakeTls`); `with_modes` is gone.
- **Changed:** `host`, `port` and the `tls` options are the server's alone:
  a user mapping, a foreign table or an attachment cannot give others.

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

