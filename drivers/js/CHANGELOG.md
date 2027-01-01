# Changelog

## Unreleased

## 0.1.12 — 2027-01-01 (preview)

- The embedded engine is 0.5.7's, with a security fix for applications that
  run statements as roles of their own (GHSA-32v3-m4qv-h6hg).

## 0.1.11 — 2026-12-31 (preview)

- A database in the process kept encrypted under a key the application
  gives: `encryptionKey` (`connect`, `Database.open`, `Pool`; in the browser too)
  and `Database.setBackupKey`.  An error's code tells a key
  that is missing, wrong or not needed (gh #87).

## 0.1.10 — 2026-12-29 (preview)

- The embedded engine may be built unmodified into closed programs: a
  permission beside its AGPL-3.0, in `COPYRIGHT`, for every version
  published so far.

## 0.1.9 — 2026-12-29 (preview)

- The database in the process is nucleus 0.5.3: a changed row syncs as its
  changed columns, and a shape may have more than 100,000 rows.
- `sync` goes on until a large shape's first copy, which comes in parts, is
  whole (gh #79).

## 0.1.8 — 2026-12-28 (preview)

- The database in the process is nucleus 0.5.2: the option `checkpoint`
  and the statement `CHECKPOINT` bound its log; a full disk fails the write
  that finds no room (`53100`), not the database.

## 0.1.7 — 2026-12-28 (preview)

- The database in the process is nucleus 0.5.1: killed while it committed
  and then cut from its power, it opens again (the end of its log was not
  synced as it opened).

## 0.1.6 — 2026-12-27 (preview)

- Fixed (security): a server that asked for the password and never proved
  it knows it was taken for the real one.  It is refused now (RFC 5802).
  Which server it is, is for TLS to say.
- The database in the process is nucleus 0.5.0.

## 0.1.5 — 2026-12-24 (preview)

- The database in the process, or in the browser, is nucleus 0.4.9: an idle session ended by
  `nc_end_session` goes at once, and `SET default_transaction_read_only`
  makes a session read-only.

## 0.1.4 — 2026-12-24 (preview)

- `{ signal }` on `query` and `queryAll`: an `AbortSignal` cancels that
  statement, and no other, while it runs (protocol version 17);
  on a server and on a database in the process.

## 0.1.3 — 2026-12-23 (preview)

- `Pool` (Node; `PoolOf` for any `connect` function): `query`,
  `queryAll`, `transaction(fn)`, `connection(fn)`, `acquire` /
  `release`; `minSize`, `maxSize`, `timeoutMs` (`PoolTimeout`, `53300`),
  `maxLifetimeMs`, `maxIdleMs`.  A connection given back has its stream
  stopped, its transaction rolled back and `DISCARD ALL` run before it is
  lent again; `file:` / `:memory:` a database the pool opens once.

## 0.1.2 — 2026-12-22 (preview)

- Fixed: a stream (`Client.stream`, `batches`) stopped by another
  statement on its connection ended as if its rows were all read — its
  next read now throws ("this stream was stopped: another statement ran
  on its connection"), so a result cut short is never taken for a whole
  one.

## 0.1.1 — 2026-12-21 (preview)

- Published by npm's trusted publishing (the release workflow's OIDC
  identity, no token), with provenance as before; nothing else differs
  from 0.1.0.

## 0.1.0 — 2026-12-16 (preview)

- The package carries the database's `COPYRIGHT` (`wasm/COPYRIGHT`) beside
  its licence and third-party notices, and `wasm/THIRD_PARTY_CRATES.md`:
  the licences of the crates compiled into the engine (nucleus PLAN.md
  §M28).
- The browser edition starts again: the engine's WebAssembly imports
  `fd_sync` and `path_rename` too (a replication slot's file, §M17.5 R1),
  which the WASI shim now answers (no files there: `EBADF`).
- Clients of a cluster (nucleus PLAN.md §M17.5 R5e, protocol version
  12), over TCP: several servers in the URL (`nucleus://u:p@a:1,b:2/db`,
  `?target=`, `load_balance=random`, `failover_timeout=`) or `hosts`,
  `target`, `loadBalance`, `failoverTimeoutMs`; `role`, `serverHost`,
  `serverPort`, `lastCommit` (a bigint), `waitCommit(token, ms)`,
  `reconnect()`.  After a failover a refused or unsent statement outside
  a transaction block runs again on the new primary; a transaction block
  cut off has its next statement refused (`08007`).  A connection lost
  is `08006`, one that cannot be made `08001`.
- Sync (nucleus PLAN.md §M16.7 Y6): `await device.sync(server, waitMs?)`
  — one round (the device's `SYNC REQUEST`, the server's `SYNC $1`, the
  answer's `SYNC APPLY $1`), the request and the answer as text so no
  value passes through a JavaScript number; `syncSettle(server, rounds)`,
  `syncPending()`.  Node's database in the process and the browser's
  WebAssembly edition alike.
- A server over HTTP, a request at a time (nucleus PLAN.md §M16.6b W2):
  `connect("https://user:pw@host:20039/ncp")` or `http://` — with
  `fetch`, for serverless and edge functions; `ConnectOptions.http`,
  `openHttp`.  What is sent in one turn of the event loop is one request
  (a pipeline whole); a transaction left open by one request refuses the
  next (`25000`) rather than run it outside; `subscribe` refused
  (`0A000`).  The browser's entry takes these URLs too.
- A server over a WebSocket (nucleus PLAN.md §M16.6b W1):
  `connect("ws://user:pw@host:20039/ncp")` or `wss://` — the server's
  `web` front end, from a browser, Node 22+, Deno or Bun (the platform's
  `WebSocket`); `ConnectOptions.webSocket`; `openWebSocket(url)`.  The
  browser's entry takes these URLs too.
- Live queries (nucleus PLAN.md §M16.6 S3): `db.subscribe(sql, params)`
  → `Subscription` — `rows` (the result, kept on this side), `records()`,
  `at`, `changes(timeoutMs)` (the next batch as `{diff, row}`, applied),
  `close()`.  Node, embedded and the browser.
- Task queues (nucleus PLAN.md §M16.5 S7): `db.queueOf(name)` →
  `QueueOf` — `add(values)` (its id), `take(limit, leaseMs)`,
  `finish(task)`, `fail(task, error, retryAfterMs)` ("retry" or "dead"),
  `process(work, { limit, leaseMs })`: each task done exactly once with
  its work, a failing one failed, a conflict run again, a lost lease left.
- Streams (nucleus PLAN.md §M16.5 S4, protocol version 10, the `w`
  message): `db.streamOf(name)` → `StreamOf` — `append(object)`,
  `consume(group, limit)` (objects, in the connection's transaction),
  `position(group)`, `wait(after, timeoutMs)`, `process(group, work, {
  limit, timeoutMs })`: a consumer group's next batch exactly once, the
  work's writes and the position committed together, a conflict run
  again, an error rolling back; `db.waitStream(name, after, timeoutMs)`
  (the server holds no transaction while it waits; embedded and
  WebAssembly too — there, without threads, a wait returns at once).
- A collection's documents (nucleus PLAN.md §M16 Q4, protocol version
  9, the `O` message): `db.collection(name)` → `Collection` — `find(filter,
  { projection, sort, skip, limit })`, `findOne`, `countDocuments`,
  `insertOne` / `insertMany` (their `_id`s), `updateOne` / `updateMany`
  / `replaceOne(filter, doc, { upsert })` → `{ matched, modified,
  upsertedId }`, `deleteOne` / `deleteMany`; objects (or JSON texts) in,
  objects out; in the connection's transaction (embedded and WebAssembly
  too).
- The package carries `wasm/THIRD_PARTY.md` beside `wasm/LICENSE`: the
  notices of the third-party code and data inside `nucleus.wasm`
  (Snowball, BSD-3-Clause; Unicode tables, Unicode License v3).
- A server's Unix socket (nucleus PLAN.md §M14.33 R2): a path as the
  host — `connect({ host: "/tmp/nucleus.sock" })` — reaches `nucleus
  server --socket` (Node, Bun, Deno); no TLS there.
- Client-side encrypted columns (nucleus PLAN.md §M14.30 K5):
  `await ColumnKey.create(master, name)` — `encrypt`, `decrypt`,
  `await blindIndex` — format 1, XChaCha20-Poly1305 in TypeScript (in a
  browser too).  Protocol version 8: `presentSubjectKey(subject, secret)`
  and `holdSubjectKey` (the `k` message, nucleus DOCS.md §8.40).
- Licence: the driver stays MIT; the database in the package
  (`wasm/nucleus.wasm`, its licence beside it) is AGPL-3.0-only — the
  package is `MIT AND AGPL-3.0-only` (the repository's COPYRIGHT).
- `queryText(sql)`: a script of statements with values as the server
  writes them — every statement's result and the first error beside them,
  not thrown (nucleus PLAN.md §M14.17 E4; the playground's backend).
- json (nucleus PLAN.md §M14.15): a `json` value arrives as what
  `JSON.parse` makes; a plain object parameter goes as json, `new
  Json(x)` sends an array or a string as json; in batches too.
- `recall` returns `as_of` too, the commit it read (nucleus PLAN.md
  §M14.24 R5): a citation is a memory's `id` and `as_of`.

- A server's SCRAM first message asking for more than 1 000 000 PBKDF2
  iterations is refused as malformed (a server could otherwise hold the
  client in the key derivation for minutes; nucleus PLAN.md §M14.29 S2).

- Memory stores (nucleus PLAN.md §M14.24): `client.remember(store,
  subject, content, { kind, confidence, expires, source, replaces })` →
  `{ id, action }`, `recall(store, subject, query, k = 10)` → records best
  first, `forget(store, id)` → whether there was one;
  `forgetSubject(subject)` → `{ erasure, rows, scrubbed, found }`
  (`FORGET SUBJECT` and its scrub, §M14.24 R2).

- In the browser (nucleus PLAN.md §M14.23 step 2): the package's
  `browser` export (`dist/browser.js`) runs the database itself, the
  engine in WebAssembly (`wasm/nucleus.wasm`, `wasm/build.sh`), with the
  same `connect` and `Client`: `connect("file:app.db")` kept in OPFS,
  `connect(":memory:")`; the engine in a worker in a page, on the calling
  thread elsewhere.  The protocol code no longer imports Node's modules
  (`core.ts`; SCRAM on WebCrypto), so Node 20 or later.

- The embedded edition (nucleus PLAN.md §M14.23): `connect("file:app.db")`,
  `connect(":memory:")` and `Database.open(path, options)` with
  `connect({ user })` run the same API on a database in this process,
  through a Node-API addon (`native/addon.c`, built by `native/build.sh`;
  Node, Bun and Deno).  `connect` takes connection strings:
  `nucleus://user:password@host:port/database?tls=true&tls_ca=…&token=…`,
  with options overriding them.

- Sparse vectors (nucleus PLAN.md §M14.12 V7): a `sparsevec` value is a
  `SparseVector` (`dims`, 0-based `indices`, `values`;
  `SparseVector.of(map, dims)`), sent and read in rows and batches.
- Vectors (nucleus PLAN.md §M14.12): a `vector` value is a
  `Float32Array`, sent and read in rows, batches and `load`.

- Pipelining (nucleus PLAN.md §M14.20 W8): `Client.pipeline(statements)`
  sends statements without waiting for each reply and gives each one's
  `Result` or `NucleusError` in its place, `PIPELINE_WINDOW` bytes at a
  time; `Client.executeMany(sql, rows)` runs a statement for many rows,
  all or none, in one transaction of their own outside a block.

- Faster reads of large results (nucleus PLAN.md §M14.20 W1): a frame's
  chunks are joined once, when the frame is whole, instead of at every
  chunk, which made a large frame's read quadratic in its size.
- Bulk load (nucleus PLAN.md §M14.11): `Client.load(table, rows |
  columns, { columns })` as columnar batches in one `COPY … FROM STDIN`;
  `Client.copy(sql, data)` with text or CSV (a string, bytes, or an
  (async) iterable such as a read stream), waiting while the connection
  is full.  A plain query answers a COPY with a refusal.
- Protocol version 7 (nucleus PLAN.md §M14.11): columnar results.
  `Client.batches(sql, params, { rows })` returns `Batches` of `Batch`es,
  each column a typed array read in place (`ColumnBatch.values`,
  `offsets`, `valid`, `isNull`, `get`, `toArray`; `Batch.toRows`).
  `Column` has the protocol's type `tag`.
- Protocol version 6 (nucleus PLAN.md §M14.11): results stream.
  `Client.stream(sql, params, { fetch })` returns a `Stream` to read with
  `for await`, a batch at a time; leaving the loop, `close()` or the next
  query stops the statement.
- Protocol version 5 (nucleus PLAN.md §M14.10): errors carry a hint,
  `NucleusError.hint` (`null` when there is none).
- A directory's (LDAP) password through PLAIN, over TLS only.
- An identity token instead of the password: `connect({ token })`.
- Over TLS, SCRAM bound to the session (SCRAM-SHA-256-PLUS) when the
  server offers it.
- Client certificates (mutual TLS): `connect({ tlsCert, tlsKey })`.
- TLS (nucleus PLAN.md §M14.25): `connect({ tls, tlsCa, tlsVerify })`, over
  `node:tls`.
- Protocol version 4 (nucleus PLAN.md §M14.25): the password is proved by
  SCRAM-SHA-256 (`node:crypto`), never sent; the server's signature is
  checked.
- Protocol version 3 (nucleus PLAN.md §M14.26): `smallint`, `integer` and
  `real` (its shortest digits) as `number`, `bytea` as `Buffer`, `time` as
  `Time`, `inet` and `cidr` as `Inet` and `Cidr`, `char(n)` and enums as
  `string` with their own column type names.

- Protocol version 2: `uuid` as the language's native uuid (a string in
  JavaScript), other registered types as their name and binary form.
- First version (nucleus PLAN.md §M14.8): every nucleus type both ways,
  parameters, errors with their SQLSTATE, transactions, passwords.
