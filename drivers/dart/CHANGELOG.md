# Changelog

## 0.1.11 — 2027-01-01 (preview)

- The embedded engine is 0.5.7's, with a security fix for applications that
  run statements as roles of their own (GHSA-32v3-m4qv-h6hg).

## 0.1.10 — 2026-12-31 (preview)

- `Database.openEncrypted`: a database in the app, or in the page, kept
  encrypted under a key the app gives; `connectTo` and `Pool.open` take
  `encryptionKey`. An error's code tells a key that is missing, wrong or
  not needed. `Database.setBackupKey` for `BACKUP` (gh #87).

## 0.1.9 — 2026-12-30 (preview)

(0.1.8 was not published.)

- `memoryBox(frozen: true)`: the caller promises not to change a value it
  has put. It is encoded when it is written, not at each put, and a put
  that changes nothing writes nothing (gh #85).
- Counting a value's bytes makes no copy of it, and is left out for a box
  without limits.
- `Database.open` finds the bundled engine in a program compiled by
  `dart build cli` too; it needed `NUCLEUS_EMBEDDED_LIB` there.
- The embedded engine may be built unmodified into closed programs: a
  permission beside its AGPL-3.0, in `COPYRIGHT`, for every version
  published so far.
- The package's `LICENSE` holds the engine's licence and notices as well,
  so Flutter's licence page shows them.

## 0.1.7 — 2026-12-29 (preview)

- The database in the process is nucleus 0.5.3: a changed row syncs as its
  changed columns, and a shape may have more than 100,000 rows.
- `sync` goes on until a large shape's first copy, which comes in parts, is
  whole (gh #79).
- An example, `example/main.dart`; the sources formatted.

## 0.1.6 — 2026-12-28 (preview)

- `BoxStore.memoryBox`: a box held in memory — `get`, `containsKey`,
  `keys`, `values`, `toMap`, `length` at once, without a `Future` — and
  written behind, writes joined; `flush`, `unsaved`, `onError`, `follow`,
  `copy` (gh #82).  `box` is as it was.
- `BoxLimits` for both kinds of box: `maxBytes`, `maxEntries`, `maxAge`,
  `evict` (`lru`, `oldest`, `none`), `keep`; `BoxStats` (gh #83).
- `Database.checkpoint()`, and `Database.open`'s option `checkpoint=16MB`:
  the log kept on disk — 16 MB by default on Android and iOS, where it was
  1 GB (gh #80).
- The database in the process is nucleus 0.5.2: the option `checkpoint`
  and the statement `CHECKPOINT` bound its log; a full disk fails the write
  that finds no room (`53100`), not the database.

## 0.1.5 — 2026-12-28 (preview)

- The database in the process is nucleus 0.5.1: killed while it committed
  and then cut from its power, it opens again (the end of its log was not
  synced as it opened).

## 0.1.4 — 2026-12-27 (preview)

- Fixed (security): a server that asked for the password and never proved
  it knows it was taken for the real one.  It is refused now (RFC 5802).
  Which server it is, is for TLS to say.
- The database in the process is nucleus 0.5.0.

## 0.1.3 — 2026-12-24 (preview)

- `CancelToken`, given to `query` or `queryAll`: cancels that statement,
  and no other, while it runs (protocol version 17);
  on a server and on a database in the process.

## 0.1.2 — 2026-12-23 (preview)

- `Pool` (`Pool.open(target)`, or `Pool(connect)`): `query`, `queryAll`,
  `transaction`, `connection`, `acquire` / `release`; `minSize`,
  `maxSize`, `timeout` (`PoolTimeout`, `53300`), `maxLifetime`,
  `maxIdle`.  A connection given back has its cursor stopped, its
  transaction rolled back and `DISCARD ALL` run before it is lent again.
- `Client.isClosed`.

## 0.1.1 — 2026-12-22 (preview)

- Fixed: a cursor stopped by another statement on its connection (or by
  its close) ended as if its rows were all read — its next `next()` now
  throws, so a result cut short is never taken for a whole one.

## 0.1.0 — 2026-12-16 (preview)

- The Dart driver (nucleus PLAN.md §M14.36 DF1): nucleus's protocol
  (version 12) in Dart, over TCP, TLS (client certificates; the password
  proved by SCRAM-SHA-256, bound to the TLS session), a Unix socket or a
  WebSocket; every type both ways, errors with their SQLSTATE and hint,
  transactions, cursors, pipelines and `executeMany`, `COPY … FROM
  STDIN`, a collection's documents, streams, task queues, live queries,
  subject keys, encrypted columns, bearer tokens, sync.
- The database in the app (§M14.36 DF2): `Database.open` (a folder, or
  `:memory:`) and its sessions through the embedded engine's C API, read
  on isolates of their own; `connectTo` by a connection string.
- The engine comes with the package (DF3): a build hook (Dart's native
  assets) downloads each target's from the release, its sum checked;
  `hooks.user_defines.nucleus_db` names a build of your own.
- The web (DF5): the engine in a Web Worker, stored in OPFS
  (`dart run nucleus_db:setup_web`); servers over the page's WebSocket;
  `Client.canWait`.
- Boxes (DF6): `BoxStore`, `Box` — Hive-like put, get, delete, watch.
- `Row` and `Column` are now `ResultRow` and `ResultColumn` (Flutter's
  widgets have those names); a live query's `Change` carries its commit
  (`at`).
