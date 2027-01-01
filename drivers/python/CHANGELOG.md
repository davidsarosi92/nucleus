# Changelog

## Unreleased

## 0.3.10 — 2027-01-01 (preview)

- The embedded engine is 0.5.7's, with a security fix for applications that
  run statements as roles of their own (GHSA-32v3-m4qv-h6hg).

## 0.3.9 — 2026-12-31 (preview)

- A database in the process kept encrypted under a key the application
  gives: `encryption_key` (`connect`, `open`, `Database`) and `set_backup_key`.  An error's code tells a key
  that is missing, wrong or not needed (gh #87).

## 0.3.8 — 2026-12-29 (preview)

- The embedded engine may be built unmodified into closed programs: a
  permission beside its AGPL-3.0, in `COPYRIGHT`, for every version
  published so far.

## 0.3.7 — 2026-12-29 (preview)

- The database in the process is nucleus 0.5.3: a changed row syncs as its
  changed columns, and a shape may have more than 100,000 rows.
- `sync` goes on until a large shape's first copy, which comes in parts, is
  whole (gh #79).

## 0.3.6 — 2026-12-28 (preview)

- The database in the process is nucleus 0.5.2: the option `checkpoint`
  and the statement `CHECKPOINT` bound its log; a full disk fails the write
  that finds no room (`53100`), not the database.

## 0.3.5 — 2026-12-28 (preview)

- The database in the process is nucleus 0.5.1: killed while it committed
  and then cut from its power, it opens again (the end of its log was not
  synced as it opened).

## 0.3.4 — 2026-12-27 (preview)

- `to_arrow` of an array of json or uuid (nucleus 0.5.0): its elements as
  text.
- Fixed (security): a server that asked for the password and never proved
  it knows it was taken for the real one.  It is refused now (RFC 5802).
  Which server it is, is for TLS to say.
- The database in the process is nucleus 0.5.0.

## 0.3.3 — 2026-12-24 (preview)

- The database in the process is nucleus 0.4.9: an idle session ended by
  `nc_end_session` goes at once, and `SET default_transaction_read_only`
  makes a session read-only.

## 0.3.2 — 2026-12-24 (preview)

- `Connection.cancel_token()`: cancels the next statement, and that one
  alone, from another thread while it runs (protocol version 17);
  on a server and on a database in the process.

## 0.3.1 — 2026-12-23 (preview)

- Fixed: after a server restart the pool lent each idle connection once
  more, and each failed its borrower's first statement (`08006`); one its
  server ended — its socket at its end, or bytes waiting nobody asked
  for — is now seen before it is lent (no round trip) and another lent,
  the pool topped back up to `min_size` beside the caller.
- Fixed: a pool's wait without a limit (`getconn(timeout=float("inf"))`,
  or a `timeout` past the platform's `time_t`) raised `OverflowError`; it
  now waits until a connection is given back.

## 0.3.0 — 2026-12-22 (preview)

- `nucleus.Pool`, a pool of connections shared by threads: `execute`,
  `transaction()` (a connection for a statement, for a transaction),
  `connection()` (for a block), `getconn` / `putconn`; `min_size`,
  `max_size`, `timeout` (`PoolTimeout`, `53300`), `max_lifetime`,
  `max_idle`.  A connection given back is left as its login left it
  before it is lent again: its transaction rolled back, then `DISCARD
  ALL` (a server before 0.4.6: `RESET ALL`, `RESET ROLE`, `UNSUBSCRIBE
  ALL`); a broken one is closed.
- Fixed: a DB-API cursor whose rows were not all fetched lost the rest,
  silently, when another statement ran on its connection (another
  cursor's, the connection's own) — its rows are read in first now, as
  psycopg's and sqlite3's cursors stay independent.  Django's
  `QuerySet.iterator()` with a query inside its loop read 100 rows of
  5,000.  A `Connection.stream` stopped so raises `InterfaceError` when
  read again, instead of ending.
- `nucleus.kombu`, a Kombu transport: nucleus as Celery's broker
  (`broker="nucleus://…"`; `pip install nucleus-db[celery]`).  Each
  queue a nucleus task queue, a message leased until acknowledged
  (`visibility_timeout`), rejected messages requeued or dropped,
  priorities, dead letters after `max_attempts`.

## 0.2.0 — 2026-12-21 (preview)

- DB-API 2.0's whole surface: the `Warning` and `InternalError` classes
  (SQLSTATE classes 25, 2D and XX raise `InternalError`), the type
  constructors `Binary`, `Date`, `Time`, `Timestamp` and their
  `…FromTicks` forms — what frameworks over DB-API drivers (Django's
  `django-nucleus` backend) look for.
- PyPI's page: classifiers, keywords and links (documentation, source,
  issues, changelog); the README's links to the licences absolute, as
  PyPI shows it.

## 0.1.1 — 2026-12-19 (preview)

- The wheel's platform tag read from the engine library itself (ELF,
  Mach-O or PE; manylinux by the newest glibc symbol it needs), so a
  wheel for any platform is built anywhere — the release's wheels for
  PyPI (nucleus PLAN.md §M28 D3).

## 0.1.0 — 2026-12-16 (preview)

- The wheel carries `THIRD_PARTY_CRATES.md` in its `.dist-info`: the
  licences of the crates compiled into the embedded library (nucleus
  PLAN.md §M28).
- Clients of a cluster (nucleus PLAN.md §M17.5 R5d, protocol version
  12): several servers in the URL (`nucleus://u:p@a:1,b:2/db`,
  `?target=`, `load_balance=random`, `failover_timeout=`) or `hosts=`,
  `target=`; `role`, `server_host`, `server_port`, `last_commit`,
  `wait_commit(token, ms)`, `reconnect()`.  After a failover a refused or
  unsent statement outside a transaction block runs again on the new
  primary; a transaction block cut off has its next statement refused
  (`08007`).  The server closing the connection is `08006`; a
  connection that cannot be made `08001`.  The URL is split by hand:
  newer Pythons' `urlsplit` refuses several servers with an IPv6 one
  among them.
- Sync (nucleus PLAN.md §M16.7 Y6): `device.sync(server, wait_ms=None)`
  — one round (the device's `SYNC REQUEST`, the server's `SYNC $1`, the
  answer's `SYNC APPLY $1`), the request and the answer as text;
  `device.sync_settle(server, rounds=10)` (rounds until nothing is left
  to send), `device.sync_pending()`.  The device is usually a database in
  the process (`connect("file:app.db")`).
- Live queries (nucleus PLAN.md §M16.6 S3): `conn.subscribe(sql,
  params)` → `Subscription` — `rows` (the result, kept on this side: the
  first in the query's order, rows that come appended, rows gone taken
  out), `records()`, `at` (the batch's commit), `changes(timeout_ms)` (the
  next batch as `(diff, row)` pairs, applied; `[]` when none came), and
  `close()`; a context manager.  Embedded too.
- Task queues (nucleus PLAN.md §M16.5 S7): `conn.queue_of(name)` →
  `QueueOf` — `add(dict)` (its id), `take(limit, lease_ms)` (dicts: id,
  attempt, the columns), `finish(task)`, `fail(task, error,
  retry_after_ms)` ("retry" or "dead"), `process(work, limit=,
  lease_ms=)`: each task done exactly once with its work, a failing one
  failed, a conflict run again, a lost lease left.
- Streams (nucleus PLAN.md §M16.5 S4, protocol version 10, the `w`
  message): `conn.stream_of(name)` → `StreamOf` — `append(dict)`,
  `consume(group, limit)` (dicts, in the connection's transaction),
  `position(group)`, `wait(after, timeout_ms)`, `process(group, work,
  limit=, timeout_ms=)`: a consumer group's next batch exactly once, the
  work's writes and the position committed together, a conflict run
  again, an exception rolling back; `conn.wait_stream(name, after,
  timeout_ms)` (the server holds no transaction while it waits;
  embedded too).
- A collection's documents (nucleus PLAN.md §M16 Q4, protocol version
  9, the `O` message): `conn.collection(name)` → `Collection` — `find(filter,
  projection, sort, skip, limit)`, `find_one`, `count_documents`,
  `insert_one` / `insert_many` (their `_id`s), `update_one` /
  `update_many` / `replace_one(filter, doc, upsert=)` → `UpdateResult`
  (`matched`, `modified`, `upserted_id`), `delete_one` / `delete_many`;
  dicts (or JSON texts) in, dicts out, a sort a dict or `(field, 1 | -1)`
  pairs; in the connection's transaction (the embedded edition too).
- The wheel carries `THIRD_PARTY.md` beside `COPYRIGHT`: the notices of
  the third-party code and data inside the embedded library (Snowball,
  BSD-3-Clause; Unicode tables, Unicode License v3).
- A date or timestamp Python cannot hold (before year 1, past 9999;
  the database has them) raised `OverflowError` in the middle of the
  replies, which stayed unread: the next query read the rest of this
  one's (`SELECT 42` came back empty, and the query after it got 42).
  Now it is a `DataError` (`22008`) once the replies are read — in a
  pipeline the statement's place holds it; a stream fails that row and
  goes on.
- `load` sends a `vector` column of float32 numpy arrays (a 2-D array,
  or a list of 1-D arrays of one dimension, without NULLs) as one block
  a batch: 900,000 SIFT vectors encoded in 0.4 s, not 2.2.
- A server's Unix socket (nucleus PLAN.md §M14.33 R2): a path as the
  host — `nucleus.connect("/tmp/nucleus.sock")` — reaches `nucleus server
  --socket`; no TLS there.
- Client-side encrypted columns (nucleus PLAN.md §M14.30 K5):
  `nucleus.columns.ColumnKey(master, name)` — `encrypt`, `decrypt`,
  `blind_index` — format 1, XChaCha20-Poly1305 in plain Python.  Protocol
  version 8: `present_subject_key(subject, secret)` and
  `hold_subject_key` (the `k` message, nucleus DOCS.md §8.40).
- Licence: the driver stays MIT; the embedded edition's library in the
  wheel is AGPL-3.0-only — the wheel is `MIT AND AGPL-3.0-only`, with
  both licences and COPYRIGHT in its `dist-info` (the repository's
  COPYRIGHT).
- json (nucleus PLAN.md §M14.15): a `json` value arrives as what
  `json.loads` makes; a `dict` parameter goes as json, `nucleus.Json(x)`
  sends a list or a string as json; in batches too (Arrow: `string`).
- `recall` returns `as_of` too, the commit it read (nucleus PLAN.md
  §M14.24 R5): a citation is a memory's `id` and `as_of`.

- A server's SCRAM first message asking for more than 1 000 000 PBKDF2
  iterations is refused as malformed (a server could otherwise hold the
  client in the key derivation for minutes; nucleus PLAN.md §M14.29 S2).

- Memory stores (nucleus PLAN.md §M14.24): `Connection.remember(store,
  subject, content, kind=, confidence=, expires=, source=, replaces=)` →
  `(id, action)`, `recall(store, subject, query, k=10)` → dicts best
  first, `forget(store, id)` → whether there was one;
  `forget_subject(subject)` → `(erasure, rows, scrubbed, found)`
  (`FORGET SUBJECT` and its scrub, §M14.24 R2).

- The embedded edition (nucleus PLAN.md §M14.23): `connect("file:app.db")`,
  `connect(":memory:")`, `nucleus.open(path, options)` and
  `nucleus.Database(path, options).connect(user=…)` run the same API on a
  database in this process, through the engine's library (`ctypes`;
  `NUCLEUS_EMBEDDED_LIB` or beside the package); `build_wheel.py` makes the
  platform wheel.  `connect` takes connection strings:
  `nucleus://user:password@host:port/database?tls=true&tls_ca=…&token=…`.

- Sparse vectors (nucleus PLAN.md §M14.12 V7): a `sparsevec` value is a
  `nucleus.SparseVector` (`dims`, 0-based `indices`, `values`;
  `SparseVector.of(dict, dims)`), sent and read in rows and batches.
- Vectors (nucleus PLAN.md §M14.12): a `vector` value is an
  `array('f')`; one or a one-dimensional float32 numpy array is sent as
  a vector, in parameters, `executemany` and `load`.
- Vector columns in batches (§M14.12 V2b): `to_numpy()` an `(n, d)`
  float32 array over the batch's bytes (NULL rows masked), `to_arrow()`
  a `fixed_size_list<float32>`; a column whose vectors differ in
  dimension stays objects.

- Pipelining (nucleus PLAN.md §M14.20 W8): `Connection.pipeline(statements)`
  sends statements without waiting for each reply and gives each one's
  `Result` or `Error` (not raised) in its place, `PIPELINE_WINDOW` bytes
  at a time; `Connection.execute_many(sql, rows)` runs a statement for
  many rows, all or none, in one transaction of their own outside a
  block — and the DB-API `Cursor.executemany` is it (it ran a statement
  at a time, each committed alone).

- Text columns of a batch (`to_list`, `to_numpy`) are decoded once and
  cut, not value by value: a million short strings 450 → 100 ms.

- Bulk load (nucleus PLAN.md §M14.11): `Connection.load(table, data,
  columns=None)` sends a pandas DataFrame, a pyarrow Table, a dict of
  columns or rows as columnar batches in one `COPY … FROM STDIN` (numpy
  columns encoded without a Python object per value; pandas' missing
  values as NULL); `Connection.copy(sql, data)` sends text or CSV (bytes,
  str, a file, chunks).  A plain query answers a COPY with a refusal.
  SQLSTATE class 57 (cancelled, timed out) is `OperationalError`.
- Protocol version 7 (nucleus PLAN.md §M14.11): columnar results.
  `Connection.batches(sql, params, rows)` yields `Batch`es whose
  `ColumnBatch`es become numpy arrays (`to_numpy()`, fixed widths without
  a copy; dates and timestamps as `datetime64`, NULLs masked) or Arrow
  arrays (`to_arrow()`, in place where Arrow's layout is the batch's);
  `Connection.numpy`, `arrow`, `pandas`, `polars` for a whole result.
  `Column` has the protocol's type `tag`.
- Protocol version 6 (nucleus PLAN.md §M14.11): results stream.
  `Connection.stream(sql, params, fetch)` iterates a statement's rows as
  they arrive, a batch at a time; closing it (or running another
  statement) stops the statement.  The DB-API cursor reads lazily through
  it: `Cursor.execute` runs one statement, `itersize` rows a batch, and a
  query's `rowcount` is -1 until its last row is read.
- Protocol version 5 (nucleus PLAN.md §M14.10): errors carry a hint,
  `Error.hint` (`None` when there is none).
- A directory's (LDAP) password through PLAIN, over TLS only.
- An identity token instead of the password: `connect(token=…)`.
- Over TLS, SCRAM bound to the session (SCRAM-SHA-256-PLUS) when the
  server offers it.
- Client certificates (mutual TLS): `connect(tls_cert=…, tls_key=…)`.
- TLS (nucleus PLAN.md §M14.25): `connect(tls=True, tls_ca=…,
  tls_verify=False)`, over `ssl`.
- Protocol version 4 (nucleus PLAN.md §M14.25): the password is proved by
  SCRAM-SHA-256 (`hashlib`, `hmac`), never sent; the server's signature is
  checked.
- Protocol version 3 (nucleus PLAN.md §M14.26): `smallint` and `integer`
  as `int`, `real` as `float` (its shortest digits), `bytea` as `bytes`,
  `time` as `datetime.time`, `inet` and `cidr` as `ipaddress` interfaces
  and networks, `char(n)` and enums as `str` with their own column type
  names.

- Protocol version 2: `uuid` as the language's native uuid (a string in
  JavaScript), other registered types as their name and binary form.
- First version (nucleus PLAN.md §M14.8): every nucleus type both ways,
  parameters, errors with their SQLSTATE, transactions, passwords.
