# Changelog

## Unreleased

## 0.1.1 — 2026-12-28 (preview)

- Released with nucleus 0.5.1; the driver is 0.1.0's.

## 0.1.0 — 2026-12-27 (preview)

- 0.1.0, the first version: an ADO.NET provider for nucleus over its own
  protocol (version 17; servers that speak version 12 or later), for
  .NET 8 and later, without dependencies.
- `NucleusConnection`, `NucleusCommand` (`$1` or `@name` parameters),
  `NucleusDataReader` (rows in batches; a result cut short throws),
  `NucleusTransaction` (isolation levels, savepoints), `NucleusBatch`
  (pipelined, all or none), `NucleusException` (`SqlState`, `Hint`),
  `NucleusFactory`; asynchronous and synchronous.
- `NucleusDataSource` and pools by connection string: a session comes
  back clean (`DISCARD ALL`) before it is lent again; sizes, lifetimes,
  timeouts.
- Every type both ways; a `numeric` past `decimal` as a
  `NucleusNumeric`, never rounded.
- Cancellation by a token, `Cancel` or the command's time limit, of that
  statement and no other.
- TLS with an authority of one's own and client certificates,
  SCRAM-SHA-256 bound to the TLS session, tokens, Unix sockets, a
  cluster's servers with failover.
- `ExecuteMany`, `Load`, `CopyIn`, live queries as `IAsyncEnumerable`,
  streams, task queues, document collections, encrypted columns, subject
  keys.
