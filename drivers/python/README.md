# nucleus — the Python driver

Pure Python (3.8+), no dependencies, DB-API 2.0 style — for a server,
or for a database inside this process (the embedded edition).

**Free to use in closed programs too:** the driver is MIT, and the embedded
engine (AGPL-3.0) may be built unmodified into any program ([Licence](#licence)).

```python
import nucleus

conn = nucleus.connect()     # 127.0.0.1:20035, user/password "nucleus"
conn.execute("INSERT INTO t VALUES ($1, $2)", [1, "one"])
print(conn.execute("SELECT * FROM t").records())
with conn.transaction():
    ...
```

Types: `bool`, `int` (smallint, integer, bigint), `float` (real by its
shortest digits, double), `decimal.Decimal`, `str` (text, `char(n)`,
enums), `bytes` (bytea; `bytearray` too as a parameter), `datetime.date`,
`datetime.time` (24:00:00 as `time.max`), `datetime.datetime` (naive for
timestamp, UTC for timestamptz), `nucleus.Interval` (and `timedelta` as a
parameter), `ipaddress.ip_interface` (inet; an address as a parameter),
`ipaddress.ip_network` (cidr), `uuid.UUID`, `array('f')` (vector; a
float32 numpy array too as a parameter), `nucleus.SparseVector`
(sparsevec: `dims`, 0-based `indices`, `values`; `SparseVector.of(dict,
dims)`), json as what `json.loads` makes (a `dict` parameter is json;
`nucleus.Json(x)` sends a list or a string as json), `list`, `None`; another
registered type is `nucleus.Ext` (its name and binary form).  Protocol
version 4: the password is proved by SCRAM-SHA-256, never sent.  TLS:
`connect(tls=True)` (the system's CAs), `tls_ca="ca.pem"`,
`tls_verify=False` (encrypted, unverified); `tls_cert=`, `tls_key=` for
a client certificate; `token=` for an identity token instead of the
password.
Errors are `nucleus.Error` subclasses with `.code` (SQLSTATE) and `.hint`
(what to do about it, or `None`); a value Python cannot hold — a date or
timestamp before year 1 or past 9999 — is a `DataError` (`22008`), the
connection ready for the next query.  Large results stream (protocol version
6): `with conn.stream(sql, params, fetch=1000) as rows: for row in rows:`
reads them as they arrive, the server sending a batch at a time and
waiting until it is read; closing early stops the statement, and a DB-API
`cursor().execute()` reads lazily the same way (`itersize` rows a batch;
one statement; `rowcount` -1 until the last row is read).

> **Changed in 0.4.6.** Another statement on the connection no longer cuts a DB-API cursor's rows short: what it has not fetched is read in first.  A `stream` it stops raises `InterfaceError` when read again; before, both ended as if every row had been read.

Cursors stay independent, as psycopg's and sqlite3's: another statement
on the connection (another cursor's, the connection's own) reads in what
a cursor has not fetched yet, its rows all there after.  A `stream` is
not read in — it is for results too large for that: another statement
stops it, and reading it after raises `InterfaceError`.  Columnar
results (protocol version 7), without a Python object per value:
`conn.numpy(sql)` (a dict of numpy arrays, masked where there are NULLs;
fixed widths read in place from the batch), `conn.arrow(sql)` (a
`pyarrow.Table`; integers, floats, text and bytea in place, in Arrow's
own layout; a `vector` column a `fixed_size_list<float32>`, and in
`numpy` an `(n, d)` float32 array read in place), `conn.pandas(sql)`, `conn.polars(sql)`, or batch by batch:
`for b in conn.batches(sql, rows=65536): b.column("x").to_numpy()`.
numpy, pyarrow, pandas and polars are optional — needed only by what
uses them.  Bulk load, the other way: `conn.load("t", df)` — a
DataFrame, an Arrow table, a dict of columns or rows, sent as columnar
batches in one `COPY` (numpy numbers, dates, timestamps and float32
vectors — a 2-D array or a list of 1-D ones — without a Python object
per value) — and `conn.copy("COPY t FROM STDIN WITH
(FORMAT csv)", open("t.csv", "rb"))` for text or CSV.  Many
statements in one round trip: `conn.pipeline([(sql, params), …])` (each
one's `Result`, or its `Error` in its place); one statement for many
rows, all or none, one commit for all: `conn.execute_many(sql, rows)`
(and the DB-API `cursor.executemany`).  Memory for a model, in a memory
store (`CREATE MEMORY STORE notes USING m`): `conn.remember("notes",
"ann", "prefers short answers", kind="preference",
expires=timedelta(days=30))` → `(id, "inserted" | "merged" |
"replaced")` (`replaces=old_id` keeps the old one as history),
`conn.recall("notes", "ann", "how to answer", k=5)` → the subject's
current memories as dicts, best first (each with `as_of`, the commit
read: cite a memory by its `id` and `as_of`; `SET request_id = 'gen-1'`
records the reads that serve a request in `nc_catalog.reads`), `conn.forget("notes", id)`;
`conn.forget_subject("ann")` → `(erasure, rows, scrubbed, found)` erases
her rows from every table with subject columns (`FORGET SUBJECT`), scrubs
the files and searches them (`found == 0`: none of their values is left).  Tests:
`tests/test_nucleus.py`; example: `examples/python/quickstart.py`.
Types from your schema: `nucleus codegen python <db> --out schema.py` writes
a dataclass per table with its `SELECT` and `from_row(row)` (DOCS §8.37).

## Cancelling a statement

```python
token = db.cancel_token()                  # of the next statement
threading.Timer(5, token.cancel).start()   # from another thread
db.execute("SELECT ...")                   # OperationalError, code 57014
```

It names that one alone: late, it stops nothing — never the
statement after it — and early, the statement ends as it starts.  The
server is asked over a connection of its own (protocol version 17;
`NotSupportedError` from an older server; a database in this process has
it too), the statement ends with `57014`, and the connection goes on.
`cancel()` is `True` if the statement was still to be answered.

> **New in 0.4.8.** `Connection.cancel_token()`.

## In this process (the embedded edition)

The same API on a database in a directory, or in memory, inside this
process — no server.  A connection string chooses, so a program moves
between the two by changing only that:

```python
conn = nucleus.connect("file:app.db")            # directory app.db, made if missing
conn = nucleus.connect("file:app.db?cache=64MB") # with options (cache, sync, wal)
conn = nucleus.connect(":memory:")               # gone when closed
conn = nucleus.connect("nucleus://nucleus:nucleus@127.0.0.1:20035/nucleus?tls=true")
conn = nucleus.connect("/tmp/nucleus.sock")      # a server's Unix socket (nucleus server --socket)

with nucleus.Database(":memory:") as db:         # several sessions on one
    a, b = db.connect(), db.connect(user="app")
```

There is no login in the process: the session is the user it names, and
the directory's file permissions guard the data.  A directory this
process has open already is shared; another process's is refused.  It
needs the engine's library: the `nucleus-db` wheel for your platform
carries it (`build_wheel.py` makes one from a build: `cargo build
--release -p nucleus-embedded`, then `python3 build_wheel.py
target/release/libnucleus_embedded.dylib`), or `NUCLEUS_EMBEDDED_LIB`
names it.  The pure-Python wheel speaks to servers only.

**Under a key.** With `encryption_key` everything the database writes to its
directory is encrypted: a new one is made under the key (32 bytes), an
existing one opens with its own alone.  The error's `code` says what is wrong with a
key: `28000` one is needed, `28P01` another is, `55000` the database is not
encrypted.  Keep the key safe and apart: without it the data is lost.
`BACKUP` of it asks for a key of its own, `nucleus.set_backup_key(key)`.

```python
conn = nucleus.connect("file:app.db", encryption_key=key)   # key: 32 bytes
```

> **New in 0.5.5.** `encryption_key` and `set_backup_key`, in the package's 0.3.9.

## Encrypted columns

A column's values encrypted here and decrypted here: the server stores
`bytea` ciphertext and never holds the key; a blind index beside it finds
equal values (nucleus PLAN.md §M14.30 K5, DOCS.md §11 — what it leaves
visible is said there).  `master` is 32 bytes the application keeps.

```python
from nucleus.columns import ColumnKey

key = ColumnKey(master, "users.email")
db.execute("INSERT INTO users VALUES ($1, $2, $3)",
           [1, key.encrypt("ann@example.com"), key.blind_index("ann@example.com")])
row = db.execute("SELECT email FROM users WHERE email_index = $1",
                 [key.blind_index("ann@example.com")]).rows[0]
key.decrypt(row[0])                     # 'ann@example.com'
```

A sealed table's rows whose key their user holds: `db.present_subject_key(subject, secret)`.

## Documents

A collection's documents by MongoDB's requests (`CREATE COLLECTION`;
nucleus DOCS.md §8.41, §10 *Documents*), in the connection's transaction:

```python
people = conn.collection("people")
people.insert_one({"name": "ann", "age": 34})          # its _id
people.find({"age": {"$gte": 30}}, {"name": 1}, [("age", -1)], limit=10)
people.update_one({"name": "ann"}, {"$inc": {"age": 1}}, upsert=True)
people.delete_many({"age": {"$lt": 18}})
```

## Streams

A stream's entries (`CREATE STREAM`; nucleus DOCS.md §8.43): appended in a
transaction, numbered by its commit; a consumer group's next batch
handled exactly once — the work's writes and the group's position
committed together, a conflict with another consumer run again; a wait
for the next entry that holds no transaction on the server:

```python
jobs = conn.stream_of("jobs")
jobs.append({"name": "resize", "image": 42})

def work(entries):                      # dicts, seq first
    for e in entries:
        conn.execute("INSERT INTO done VALUES ($1)", [e["seq"]])

jobs.process("workers", work, limit=100, timeout_ms=30000)  # entries processed
jobs.wait(after=0, timeout_ms=1000)     # the newest seq
```

## Task queues

A task queue's tasks (`CREATE QUEUE`; nucleus DOCS.md §8.45): added (a
row), taken under a lease, each done exactly once — the work's writes and
the task's `FINISH` committed together; a task whose work fails is failed
into a retry after the backoff or, past its attempts, a dead letter; one
whose lease ran out while it worked is left to the worker that took it
again:

```python
jobs = conn.queue_of("jobs")
jobs.add({"kind": "resize", "priority": 0})   # its id

def work(task):                         # a dict: id, attempt, the columns
    conn.execute("INSERT INTO thumbnails VALUES ($1)", [task["id"]])

jobs.process(work, limit=10)            # tasks finished
[task] = jobs.take(lease_ms=60000)      # or by hand: take, then
jobs.fail(task, "timeout")              # finish(task) / fail(...): "retry" | "dead"
```

## A pool

> **New in 0.4.6.** `nucleus.Pool`, a pool of connections shared by threads.

```python
pool = nucleus.Pool("nucleus://app:secret@db.internal/app", max_size=10)
pool.execute("INSERT INTO t VALUES ($1)", [1])   # a connection for a statement
with pool.transaction() as c:                    # … for a transaction
    c.execute("UPDATE t SET n = n + 1")
with pool.connection() as c:                     # … for the block
    c.execute("SET statement_timeout = '2s'")
    ...
# in this process: nucleus.Pool(connect=nucleus.Database("app.db").connect)
```

Up to `max_size` connections (10), `min_size` kept open (0), made by
`nucleus.connect(...)` with the arguments given — a cluster's `hosts`
and `target` too (a pool per target: one for writes, one for reads) —
or by `connect=`, a function.  A connection given back is left as its
login left it before it is lent again: its transaction rolled back, a
stream left unread stopped, then `DISCARD ALL` (its settings, `SET
ROLE`, live queries and presented keys gone; a server before 0.4.6:
`RESET ALL`, `RESET ROLE`, `UNSUBSCRIBE ALL`; `reset=False`: only the
rollback).  One that broke, or has lived `max_lifetime` seconds (3600),
is closed instead; one idle past `max_idle` (600) beyond `min_size` is
closed when next seen; one its server ended (a server restarted) is
seen before it is lent, with no round trip, and another lent.  A wait
past `timeout` (30 s; `float("inf")`: none) raises
`nucleus.PoolTimeout` (`53300`).

> **Changed in 0.3.1.** An idle connection its server ended is not lent (before, it failed its borrower's first statement once, `08006`); a wait without a limit works (it raised `OverflowError`).  `getconn()` / `putconn(c)` lend by
hand; `stats()`; `close()`.  Django: `OPTIONS: {"pool": True}`
(`django-nucleus-db`).

## Celery and Kombu

> **New in 0.4.6.** `nucleus.kombu`, a Kombu transport: nucleus as Celery's broker (`pip install nucleus-db[celery]`).

```python
import nucleus.kombu                 # makes nucleus:// known to Kombu
app = Celery("app", broker="nucleus://user:password@127.0.0.1:20035/nucleus")
app.conf.broker_transport_options = {"visibility_timeout": 1800}
```

Each Kombu queue is a nucleus task queue (`kombu_<queue>`), made when
declared.  A message is taken under a lease (`visibility_timeout`,
seconds, 30 minutes) and gone once acknowledged; a worker that dies
leaves it to be taken again when the lease runs out, up to
`max_attempts` times (100), then it goes to the queue's dead letters
(`kombu_<queue>_dead`).  `reject(requeue=True)` makes it available at
once.  `priority` is the message's, lower first (as Kombu's Redis
transport).  Delivery is at least once, as with Redis or SQS.  Direct
exchanges only: no fanout (Celery's remote control and broadcasts),
which Celery turns off by itself.  Options (`broker_transport_options`):
`visibility_timeout`, `max_attempts`, `queue_name_prefix`,
`polling_interval` (0.1 s), and the connection's (`tls`, `tls_ca`,
`tls_cert`, `tls_key`, `token`, `hosts`).

## Live queries

A query's result kept as the commits change it (nucleus DOCS.md §8.47):

```python
with conn.subscribe("SELECT id, title FROM tasks WHERE done = $1", [False]) as s:
    print(s.rows)                       # the result now
    while True:
        for diff, row in s.changes(30000):   # waits up to 30 s for a change
            print(diff, row)            # +1 came, -1 went (an update: both)
        render(s.rows)                  # kept on this side
```

## Sync

A database in the process as a device that holds a server's rows and
writes them offline (nucleus DOCS.md §8.48):

```python
device = nucleus.connect("file:app.db")
server = nucleus.connect("nucleus://user:pw@host/db")
device.execute("SYNC SHAPE mine AS SELECT * FROM todos WHERE list = 1")
device.sync(server)                  # one round; wait_ms=30000 waits for a change
device.execute("UPDATE todos SET done = true WHERE id = 1")   # offline too
device.sync_settle(server)           # rounds until nothing is left to send
device.query("SELECT * FROM nc_sync_refused")  # what the server refused
```

## A cluster

Several servers named, the one wanted found among them by the role each
says it has (protocol version 12), and found again after a failover:

```python
db = nucleus.connect("nucleus://user:pw@db1,db2,db3/app")          # the primary
reader = nucleus.connect("nucleus://user:pw@db1,db2,db3/app?target=prefer-replica")
db.execute("INSERT INTO t VALUES (1)")
reader.wait_commit(db.last_commit, 5000)    # True: the replica has it
```

`target=` is `primary` (the default), `any`, `replica` or
`prefer-replica`; `load_balance=random` shuffles the servers first;
`connect(host=..., hosts="b:20035,c:20035", ...)` the same as
arguments.  `role`, `server_host`, `server_port`, `reconnect()`.  Outside a transaction block, a statement a former primary refused
(`25006`) or one not sent because the connection had closed runs again on
the primary found anew (looked for up to the failover timeout, 30 s);
one whose connection died while it ran fails with `08006` (its outcome
unknown) and the next statement connects anew.  Inside a transaction
block the transaction went with the connection: the next statement is
refused with `08007` — a `ROLLBACK` passes — and the one after runs on
the new primary.  What the session set (`SET`, prepared statements) does
not come along; the commit token does (nucleus DOCS.md §9 "Clients of a
cluster").

## Licence

The driver: MIT — see [LICENSE](https://github.com/davidsarosi92/nucleus/blob/main/drivers/python/LICENSE).  The embedded edition's library in the wheel is the database,
AGPL-3.0-only with a permission to embed it (the repository's [COPYRIGHT](https://github.com/davidsarosi92/nucleus/blob/main/COPYRIGHT)):
a closed program may carry it unmodified, given its notices and where its
source is; a modified engine is under the AGPL alone.  A program that only
reaches a nucleus server needs neither.
