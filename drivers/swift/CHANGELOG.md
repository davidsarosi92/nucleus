# Changelog

## Unreleased

## 0.2.6 — 2027-01-01 (preview)

- The embedded engine is 0.5.7's, with a security fix for applications that
  run statements as roles of their own (GHSA-32v3-m4qv-h6hg).

## 0.2.5 — 2026-12-31 (preview)

- A database in the process kept encrypted under a key the application
  gives: `Database.open(…, encryptionKey:)` and `Database.setBackupKey`.  An error's code tells a key
  that is missing, wrong or not needed (gh #87).

## 0.2.4 — 2026-12-29 (preview)

- The embedded engine may be built unmodified into closed programs: a
  permission beside its AGPL-3.0, in `COPYRIGHT`, for every version
  published so far.

## 0.2.3 — 2026-12-29 (preview)

- The database in the process is nucleus 0.5.3: a changed row syncs as its
  changed columns, and a shape may have more than 100,000 rows.
- `sync(with:)` goes on until a large shape's first copy, which comes in parts, is
  whole (gh #79).

## 0.2.2 — 2026-12-28 (preview)

- The database in the process is nucleus 0.5.2: the option `checkpoint`
  and the statement `CHECKPOINT` bound its log; a full disk fails the write
  that finds no room (`53100`), not the database.  On iOS 16 MB of log are kept
  by default.

## 0.2.1 — 2026-12-28 (preview)

- The database in the process is nucleus 0.5.1: killed while it committed
  and then cut from its power, it opens again (the end of its log was not
  synced as it opened).

## 0.2.0 — 2026-12-27 (preview)

- Fixed (security, in the C driver): a server that asked for the password and
  never proved it knows it was taken for the real one.  It is refused now (RFC 5802).
  Which server it is, is for TLS to say.
- TLS, by the system's Network framework: `Connection.connect(…, tls:
  TLS())` — the system's CAs, CAs of one's own, a client certificate
  (PKCS #12 or a `SecIdentity`), the login bound to the session; for each
  of a cluster's servers and a cancellation too.  Apple's systems; on
  Linux it throws.
- The size budget is 20 MiB on arm64 (was 13 MiB): as Android's, for nucleus
  0.5.0's schemas, types, row locks and stored routines.
- The database in the process is nucleus 0.5.0.

## 0.1.3 — 2026-12-24 (preview)

- `Connection.cancelToken()`: cancels the next statement, and that one
  alone, from another thread while it runs (protocol version 17); on a
  server and on a database in the app.
- `Connection(adopting:cancelling:)`: how a connection over a transport
  of one's own sends its cancellations.
- Fixed: a value's text wrote an array's elements without quotes, so
  `{"a,b",c}` came out as three; and intervals, floats and years BC in
  forms of its own (gh #65).  It is the server's text now.

## 0.1.2 — 2026-12-23 (preview)

- The size budget is 13 MiB on arm64 (was 12 MiB), as Android's: an app's
  engine, 12,595,896 bytes, passed 12 MiB by 13 KB with nucleus 0.4.7's
  fixes and the audit log's retention.

## 0.1.1 — 2026-12-22 (preview)

- On the C driver 0.1.1: a cursor stopped by another statement on its
  connection throws when read again, instead of ending.

## 0.1.0 — 2026-12-16 (preview)

- The XCFramework carries the database's licence notices (`LICENSE`,
  AGPL-3.0-only, `COPYRIGHT`, `THIRD_PARTY.md`, `THIRD_PARTY_CRATES.md`)
  in its top directory
  (nucleus PLAN.md §M28).
- The size budget is 12 MiB on arm64 (was 11 MiB), as Android's: an app's
  engine, 11,922,736 bytes, passed 11 MiB by 388 KB with nucleus's time
  series and graph algorithms (nucleus PLAN.md §M17).
- Clients of a cluster (nucleus PLAN.md §M17.5 R5b): `connect(hosts:,
  target:, loadBalance:, failoverTimeoutMs:)`; `role`, `serverPort`,
  `lastCommit`, `waitCommit(_:timeoutMs:)` — the C driver's failover
  rules.
- Sync (nucleus PLAN.md §M16.7 Y6): `device.sync(with: server, waitMs:)`
  — one round (the device's `SYNC REQUEST`, the server's `SYNC $1`, the
  answer's `SYNC APPLY $1`); `syncSettle(with:rounds:)`, `syncPending()`.
  The device is usually a `NucleusEmbedded` database.
- Live queries (nucleus PLAN.md §M16.6 S3): `db.subscribe(sql, params)`
  → `Subscription` — `rows` (the result, kept on this side), `at`,
  `changes(timeoutMs:)` (the next batch as `Change(diff:row:)`, applied),
  `close()`.  Embedded too.
- Task queues (nucleus PLAN.md §M16.5 S7): `db.queueOf(name)` →
  `QueueOf` — `add(_:)` (its id), `take(limit:leaseMs:)` (rows: id,
  attempt, the columns), `finish(_:)`, `fail(_:error:retryAfterMs:)`
  ("retry" or "dead"), `process(limit:leaseMs:_:)`: each task done exactly
  once with its work, a failing one failed, a conflict run again, a lost
  lease left.
- Streams (nucleus PLAN.md §M16.5 S4, protocol version 10, through
  `nc_wait_stream`): `db.streamOf(name)` → `StreamOf` — `append([column:
  value])`, `consume(group, limit:)` (in the connection's transaction),
  `position(group)`, `wait(after:timeoutMs:)`, `process(group, limit:,
  timeoutMs:) { entries in … }`: a consumer group's next batch exactly
  once, the work's writes and the position committed together, a
  conflict run again, an error rolling back; `db.waitStream(_:after:
  timeoutMs:)`; embedded too.
- A collection's documents (nucleus PLAN.md §M16 Q4, protocol version
  9, through `nc_document`): `db.collection(name)` → `DocumentCollection`
  — `find(filter, FindOptions)`, `findOne`, `countDocuments`,
  `insertOne` / `insertMany`, `updateOne` / `updateMany` /
  `replaceOne(filter, doc, upsert:)` → `UpdateResult`, `deleteOne` /
  `deleteMany`; JSON texts in and out; embedded too.
- A server's Unix socket (nucleus PLAN.md §M14.33 R2), through the C
  driver: a path as the host reaches `nucleus server --socket`.
- Client-side encrypted columns (nucleus PLAN.md §M14.30 K5):
  `ColumnKey(master:name:)` — `encrypt`, `decrypt`, `blindIndex`;
  `Connection.presentSubjectKey` and `holdSubjectKey` (protocol version 8,
  the `k` message).
- The size budget is 10 MiB on arm64 (was 9 MiB): an app's engine,
  9,443,936 bytes, passed 9 MiB by 6.6 KB (nucleus PLAN.md §M14.23).
- The size budget is 9 MiB on arm64 (was 8 MiB): the engine's JSON
  (nucleus PLAN.md §M14.15 J1–J3) took an app's engine to 7.71 MiB, and
  Android's to 8.17 MiB.
- json (nucleus PLAN.md §M14.15): `Value.json`, a `json` value's text,
  both ways.
- The first version (nucleus PLAN.md §M14.23 step 3): `Nucleus` over the
  C driver — `Connection` (`query`, `execute`, `executeMany`, `pipeline`,
  `cursor`, `copy`, `transaction`), `Value` for every nucleus type — and
  `NucleusEmbedded`, a database in the app over
  `NucleusEmbedded.xcframework` (`Database.open`, `open(named:)`,
  `connect`, `close`).
