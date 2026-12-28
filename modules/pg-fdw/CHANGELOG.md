# Changelog

## Unreleased

## 0.2.1 — 2026-12-28 (preview)

- `Connector::writes`: its servers may be attached to be written
  (`ATTACH SERVER … OPTIONS (writable 'true')`, nucleus 0.5.1).

## 0.2.0 — 2026-12-27 (preview)

- `UPDATE … SET n = n + 1` and `SET a = b`, computed there; `RETURNING`.
- `IMPORT FOREIGN SCHEMA` of a schema that is not there: `3F000`.
- `uuid[]`, `json[]` and `jsonb[]` columns come as arrays (they came as
  text): nucleus 0.5.0 has arrays of those types.
- **Changed:** `sslmode` is `verify-full` unless given, `prefer` on this
  machine alone (§M30 A13); less to another machine is an administrator's
  to write.  New options `tls_ca` and `tls_pin`.  `Postgres::new` takes what
  makes a checked TLS and an unchecked one; `with_modes` is gone.
- **Changed:** `host`, `port` and the TLS options are the server's alone.

## 0.1.2 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.1 — 2026-12-19 (preview)

- `GROUP BY` and `count`, `sum`, `min`, `max` right above a foreign
  table computed by PostgreSQL; a join of two foreign tables of one
  server done there (PLAN.md §M24.5 Y4a, Y4b).
- `ANALYZE` of a foreign table, PostgreSQL's `TABLESAMPLE` for a large
  one (Y4c).
- `INSERT`, `UPDATE`, `DELETE` in one remote transaction with the local
  one (Y4d, Y4e).
- `ATTACH SERVER … AS …`: a remote schema read by name (Y8).
- A join's many keys as a Bloom filter; reads timed (Y9).
- A live copy kept by logical replication (`live_slot`, `publication`,
  `freshness_ms`) (Y10).

## 0.1.0 — 2026-12-17 (preview)

- A client of PostgreSQL's frontend/backend protocol v3 for federation
  (PLAN.md §M24): TCP (IPv4, IPv6) with optional TLS through
  `nucleus_client::Tls` (`sslmode` disable, prefer, require,
  verify-full); logins by trust, cleartext password, MD5 and
  SCRAM-SHA-256 (SCRAM-SHA-256-PLUS over TLS); a session pinned to UTC,
  ISO dates, `postgres` intervals, round-tripping floats, hex `bytea`
  and `search_path = pg_catalog`; the simple and extended query
  protocols with text parameters, rows fetched in batches from a portal,
  `COPY … TO STDOUT` streamed; transactions, savepoints and exported
  snapshots; cancel requests; every wait bounded.
- The `postgres` connector (`Postgres`): a PostgreSQL table as a
  foreign table — postgres_fdw's options, the password as a secret, one
  `REPEATABLE READ READ ONLY` transaction a read, rows by a cursor,
  conjuncts and limits sent where PostgreSQL decides them as nucleus
  does (text ranges under `COLLATE "C"`), `IMPORT FOREIGN SCHEMA`, the
  address check for roles other than an administrator; top-n
  (`ORDER BY … LIMIT`) sent, pgvector's distances among the keys, its
  `vector` columns read as nucleus's.
- PostgreSQL's text values read as nucleus's by type OID (`convert`),
  through nucleus-sql's own input functions; identifier and literal
  quoting (`quote`).

