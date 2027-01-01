# Changelog

## Unreleased

## 0.2.9 — 2027-01-01 (preview)

- The embedded engine is 0.5.7's, with a security fix for applications that
  run statements as roles of their own (GHSA-32v3-m4qv-h6hg).

## 0.2.8 — 2026-12-31 (preview)

- A database in the process kept encrypted under a key the application
  gives: `Database.open(…, encryptionKey)` and `Database.setBackupKey`.  An error's code tells a key
  that is missing, wrong or not needed (gh #87).

## 0.2.7 — 2026-12-29 (preview)

- The embedded engine may be built unmodified into closed programs: a
  permission beside its AGPL-3.0, in `COPYRIGHT`, for every version
  published so far.

## 0.2.6 — 2026-12-29 (preview)

- The database in the process is nucleus 0.5.3: a changed row syncs as its
  changed columns, and a shape may have more than 100,000 rows.

## 0.2.5 — 2026-12-28 (preview)

- The database in the process is nucleus 0.5.2.
- 16 MB of log are kept on the device before it is let go of, where it was
  1 GB; the option `checkpoint=<size>` says otherwise, and the statement
  `CHECKPOINT` lets go of it now (gh #80).
- A full disk fails the write that finds no room (`53100`), not the
  database: reads go on, and writes once there is room (gh #81).

## 0.2.4 — 2026-12-27 (preview)

- Fixed (security, in the Java driver): a server that asked for the password
  and never proved it knows it was taken for the real one.  It is refused now (RFC 5802).
  Which server it is, is for TLS to say.
- The size budget is 20 MiB on arm64-v8a (was 13 MiB): the engine, 14,744,752
  bytes, has nucleus 0.5.0's schemas, types, row locks and stored
  routines in it (0.4.9: 13,331,728).
- The database in the process is nucleus 0.5.0.

## 0.2.3 — 2026-12-24 (preview)

- `cancelToken()`: cancels the next statement, and that one alone, from
  another thread while it runs — on a database in the app and on a
  server (protocol version 17).

## 0.2.2 — 2026-12-22 (preview)

- The Java driver 0.2.2 inside: a cursor stopped by another statement on
  its connection throws when read again, instead of ending as if its
  rows were all read.

## 0.2.1 — 2026-12-22 (preview)

- The Java driver's 0.2.1 inside (its README corrected); nothing else
  changed.

## 0.2.0 — 2026-12-21 (preview)

- The Java driver's 0.2.0 inside, its JDBC classes left out (Android's
  `java.sql` lacks parts of what they need).
- The package and the Maven group are `org.nucleusdb.android` and
  `org.nucleusdb` (`org.nucleusdb:nucleus-android`), before the first
  version on Maven Central; they were `io.github.davidsarosi92.nucleus.android`
  and `io.github.davidsarosi92`.

## 0.1.1 — 2026-12-19 (preview)

- The Java driver's 0.1.1 inside; the AAR published on Maven Central as
  `io.github.davidsarosi92:nucleus-android` with its pom, sources and
  javadoc jars (nucleus PLAN.md §M28 D3).

## 0.1.0 — 2026-12-16 (preview)

- The library's own version, `version` in `gradle.properties` (0.1.0;
  nucleus PLAN.md §M28 D1, `docs/compatibility.md`).
- The AAR carries the licence notices, `META-INF/nucleus/`: the
  database's (`LICENSE`, AGPL-3.0-only, `COPYRIGHT`, `THIRD_PARTY.md`)
  and the driver's (`LICENSE-MIT`), `THIRD_PARTY_CRATES.md` (the crates
  compiled into the engine) — Java resources, so an app built with
  it carries them too (nucleus PLAN.md §M28).
- The size budget is 13 MiB on arm64-v8a (was 12 MiB, 11 MiB before
  sync): the engine, 12,602,352 bytes, passed 12 MiB by 19 KB with
  nucleus's time series, graph algorithms and the cluster's fixes
  (nucleus PLAN.md §M17, gh #36–#41).
- A server's cluster through the Java driver's `Config.hosts` and
  `target` (nucleus PLAN.md §M17.5 R5c).
- Sync with a server (nucleus PLAN.md §M16.7 Y6): the Java driver's
  `sync(server)`, `syncSettle`, `syncPending` on a session of the
  database in the app; tested on a device (`aDeviceSyncsWithAServer`).
- The shared Java conformance cases include live queries (17 cases).
- The size budget is 10 MiB on arm64-v8a (was 9 MiB, at first 8 MiB):
  encryption at rest, JSON Schema, backups, the native protocol's server
  and faster scans and joins (nucleus PLAN.md §M14.15–§M14.33) took it
  to 9.02 MiB; the engine's JSON (§M14.15 J1–J3) had taken it to 8.17.
- The first version (nucleus PLAN.md §M14.23 step 3): `Database.open(path,
  options)`, `open(context, name)`, `connect(user, database)` (the Java
  driver's `NucleusClient` over a session in the process), `close()`,
  `engineVersion`; the engine and its JNI glue in
  `libnucleus_android.so` for arm64-v8a and x86_64.
