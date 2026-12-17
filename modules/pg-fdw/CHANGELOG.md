# Changelog

## Unreleased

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
- PostgreSQL's text values read as nucleus's by type OID (`convert`),
  through nucleus-sql's own input functions; identifier and literal
  quoting (`quote`).
