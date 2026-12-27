# Changelog

## Unreleased

## 0.1.0 — 2026-12-27 (preview)

- The Go driver (nucleus PLAN.md §M30 B2): nucleus's protocol (version 17;
  servers down to version 7) in Go, no dependencies outside the standard
  library.
- An API of its own: `Connect`, `Exec`, streamed `Query`, `QueryRow`,
  `Pipeline`, `ExecMany`, `CopyIn`, `Load`, `QueryBatches`, `Transaction`.
- A `database/sql` driver, `nucleus`: isolation levels, read-only
  transactions, `DISCARD ALL` before a pooled connection is used again.
- Every type of nucleus's both ways: exact numerics, dates and intervals,
  arrays, uuid, inet and cidr, json, vectors, sparse vectors, enums,
  registered types.
- Contexts cancel the statement they were given to, on the server, and no
  other; `CancelToken` does so without a context.
- TLS, client certificates, SCRAM-SHA-256 bound to the TLS session, tokens
  (OpenID Connect), a directory's passwords over TLS only, Unix sockets.
- Clusters: several hosts, a target, load balancing, the new primary found
  after a failover, commit tokens.
- Live queries, streams, queues, document collections, encrypted columns,
  subjects' keys.
