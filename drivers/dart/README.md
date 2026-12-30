# The Dart and Flutter driver

`nucleus_db`: nucleus in Dart (3.10+) and Flutter — a server over
nucleus's own protocol, or the database inside the app (the embedded
engine, no server), on the Dart VM, Android, iOS, macOS, Windows, Linux
and the web. The protocol is plain Dart with no dependencies; the
engine comes with the package (its build hook).

**Free to use in closed programs too:** the driver is MIT, and the embedded
engine (AGPL-3.0) may be built unmodified into any program ([Licence](#licence)).

```dart
import 'package:nucleus_db/nucleus_db.dart';

final db = await connect(); // 127.0.0.1:20035, nucleus / nucleus
await db.query(r'INSERT INTO t VALUES ($1, $2)', [1, Decimal.parse('9.99')]);
for (final r in (await db.query('SELECT * FROM t')).records()) print(r);
await db.transaction((tx) => tx.query('UPDATE t SET n = n + 1'));
await db.close();
```

## The database in the app

```dart
final db = await Database.open('${dir.path}/shop'); // ':memory:' for one in memory
final c = await db.connect(); // a session: the same API as a server's connection
await c.query('CREATE TABLE t (id INT PRIMARY KEY, name TEXT)');
await db.close(); // its sessions end; a folder is checkpointed and free again
```

Or by a connection string: `connectTo('file:shop?cache=64MB')`,
`connectTo(':memory:')`, `connectTo('nucleus://user:pw@host/db')`,
`connectTo('wss://host:20039/ncp')`. A `file:` or `:memory:` database
opened this way closes with its connection.

The engine runs beside the app's isolate: opening and closing on a
short-lived isolate, each session read on one of its own, so a long
statement never holds up the UI. Each `connect()` is a session; several
run at once. There is no login: `connect(user: …)` says who the session
runs as.

**The log's size.** What is written goes to a log first (`wal/`), let go
of from time to time: past 16 MB on Android and iOS, 1 GB elsewhere, or
as the option says — `Database.open(path, 'checkpoint=32MB')`; the files
may take twice that. `await db.checkpoint()` lets go of it now: for when
the app goes to the background, where it may be killed, not closed.

> **New in 0.5.2.** `Database.checkpoint()` and the option `checkpoint`.

**Under a key.** `Database.openEncrypted(path, key)` keeps everything the
database writes to its directory encrypted, in a page's storage too: a
new one is made under the key (32 bytes), an existing one opens with its
own alone. The error's `code` says what is wrong with a key: `28000` one
is needed (`Database.open` says it too), `28P01` another is, `55000` the
database is not encrypted. Keep the key in the platform's key store
(`flutter_secure_storage`, for one): without it the data is lost.
`BACKUP` of it asks for a key of its own, `Database.setBackupKey(key)`.
`connectTo` and `Pool.open` take `encryptionKey`.

> **New in 0.5.5.** `Database.openEncrypted`, `Database.setBackupKey` and `encryptionKey`, in the package's 0.1.10.

**A full disk** fails the write that finds no room, `NucleusError` with
the code `53100`; reads go on, and writes once there is room. After a
failed sync (`58030`, `an earlier sync failed; reopen the database`)
writes are refused until the database is opened again: `close()` throws
then too, but the folder is free, and `Database.open` finds everything
that was committed.

> **Changed in 0.5.2.** A full disk was `58030`, and every later call failed, reads too, until the database was opened again.

**Where the engine comes from:** the package's build hook (Dart's
native assets) puts the engine for the target being built into the app
— downloaded from the release matching the package's version, its
SHA-256 checked, cached. Nothing to install, no Rust. To use a build of
your own, in the app's `pubspec.yaml`:

```yaml
hooks:
  user_defines:
    nucleus_db:
      library: path/to/libnucleus_embedded.dylib   # this file, whatever the target
      # engines: path/to/dir   # nucleus_embedded-<version>-<target>.<ext>
      #                        # files, as scripts/dart-engines.sh builds them
      # engine: none           # no engine: Database.open says so
```

`NUCLEUS_EMBEDDED_LIB` (an environment variable) names a library to
load instead when the program runs on the Dart VM.

**On the web**, the engine is the one compiled to WebAssembly, run in a
Web Worker of the page, its storage in OPFS (it lasts across reloads;
one tab holds a database at a time). Put its files into the app's
`web/` first:

```sh
dart run nucleus_db:setup_web   # into web/nucleus/: the worker, the engine, their licences
```

`Database.open('shop')` then works as above. A page reaches a server
over a WebSocket only. In a page the engine runs one statement at a
time to its end, so nothing there may wait: `Client.canWait` is false,
a cursor's whole result is made at once (bounded: 256 MB), and a wait
(`changes(timeoutMs: …)`, `waitStream`) holds every session up for its
timeout — poll with a timeout of 0.

## Boxes

Hive-like key–value boxes over the same database: a box is a
collection, each entry a document `{_id: key, v: value}` — SQL and the
document API see them too.

```dart
final store = BoxStore(await db.connect(), db.connect);
final settings = await store.box<Object?>('settings');
await settings.put('theme', 'dark');
await settings.putAll({'lang': 'hu', 'size': 14}); // in one commit
await settings.get('theme'); // 'dark'
await settings.get('missing', defaultValue: 'x');
await settings.delete('lang');
settings.watch(key: 'theme').listen((e) => print('${e.key}: ${e.value}'));
```

Keys are `String`s or `int`s; values are what json holds (maps, lists,
strings, numbers, booleans, null). `keys()`, `values()` and `toMap()`
come in key order: texts before numbers. `watch()` reports each commit's
changes — any session's, any process's writing the database — from a
live query on a session of its own; `watching()` returns once it is set
up. In a page it is polled every 50 ms: a key changed twice between
two looks comes once, with its last value.

### A box in memory

> **New in 0.5.2.** `memoryBox`, in the package's 0.1.6.

`box` asks the database at each read. For an interface that must answer at
once (a cache's), or for many small reads, open the same box in memory:

```dart
final cache = await store.memoryBox<Object?>('cache', onError: (e, _) => log('$e'));
cache.put('a', {'n': 1});        // in memory now, written behind
final a = cache.get('a');        // no Future; also containsKey, keys, values, toMap, length
await cache.put('b', 2);         // or wait until it is durable
await cache.flush();             // everything so far is: when the app goes to the background
```

- Every entry is in memory: it is for what fits there.
- Writes made while a commit runs are joined, a key written many times
  once. What is written is the value as it was when it was put.
- A write that fails leaves memory as it is, and goes again with the next
  write or `flush()`; `unsaved` counts such entries. Its error is the
  `Future`'s. With `onError` it is told there too, and a `Future` nobody
  waits for raises nothing; without it, that is an unhandled error.
- The box takes itself for the only writer. With `follow: true` it takes
  over what other sessions write (a live query on a session of its own).
- Values are shared with the caller, as in a `Map`; with `copy: true` they
  are copied on their way in and out.
- It writes on a session of its own, so never within a transaction of
  `store.client`'s.

> **New in 0.5.4.** `frozen`, in the package's 0.1.9.

Each put encodes its value, for the box writes it as it was then. If a value
put (or read) is never changed afterwards, say so:

```dart
final cache = await store.memoryBox<Object?>('cache', frozen: true, onError: (e, _) => log('$e'));
```

- A value is then encoded when it is written: put a hundred times while a
  commit runs, once. For large values rewritten often this is most of a
  put's time (100 puts of 570 kB: 180 ms before, 0.3 ms now).
- A put that changes nothing writes nothing (unless `maxAge`,
  `Evict.oldest` or `follow` want it written).
- What only the encoding tells comes with the put's `Future` instead of at
  once: a value json does not hold (`22023`), or one larger than `maxBytes`
  (`53400`). Such an entry leaves the box; the others are written.
- With `maxBytes` the box may be over its limit until the commit.

`nucleus_graphql` puts the `graphql` package's `Store` over it.

### Limits

> **New in 0.5.2.** `BoxLimits`, in the package's 0.1.6.

Both kinds of box can be held to a size and an age:

```dart
final cache = await store.memoryBox<Object?>('cache',
    limits: BoxLimits(maxBytes: 20 << 20, maxEntries: 5000, maxAge: Duration(days: 7),
        evict: Evict.lru, keep: (key) => key == 'root'));
print(cache.stats);              // entries, bytes, evicted, expired (box: await box.stats())
```

- Over a limit, entries leave until the box is at 90 % of it (`target`):
  the least recently used (`Evict.lru`), the least recently written
  (`Evict.oldest`), or none, the write refused with `53400` (`Evict.none`).
  An entry larger than `maxBytes` alone is refused too.
- Those `keep` names never leave for room.
- An entry older than `maxAge` is not read any more, and is deleted.
- When an entry was last read is kept in memory, saved by `flush()` and
  `close()`: an app killed before forgets the reads since, not the entries.
- `maxBytes` counts the entries as json. The files hold old versions and
  the log too: bound the log with `Database.open`'s option `checkpoint`.
- The limits are the opened box's, not the collection's: a program without
  them writes past them.

## Sync

A database in the app syncs with a server (nucleus DOCS.md §8.48):
`await device.sync(server)` runs a round, `syncSettle(server)` rounds
until the device has nothing left to send, `syncPending()` counts what
it has. The server runs with `--history`.

## Types

| nucleus | Dart |
|---|---|
| boolean | `bool` |
| smallint, integer, bigint | `int` |
| real, double precision | `double` (a real as its shortest digits: `0.1`) |
| numeric | `Decimal` (exact) |
| text, `char(n)`, enums | `String` |
| bytea | `Uint8List` |
| date, timestamp, timestamptz | `DateTime` in UTC (a `DateTime` parameter is an instant) |
| time | `Time` |
| interval | `Interval` (months, days, µs) |
| inet, cidr | `Inet`, `Cidr` |
| uuid | `Uuid` |
| vector | `Float32List` |
| sparsevec | `SparseVector` (dimensions, positions from 0, values) |
| json | what `jsonDecode` makes. A `Map` parameter is sent as json. `Json(x)` sends any value as json, and `Json.text(s)` sends a JSON text as it is. |
| arrays | `List` |
| another registered type | `Ext` (its name and binary form) |
| NULL | `null` |

Rows are read by position (`row[0]`) or by column name (`row['name']`).
`Result.records()` gives them as maps.

## Connecting

```dart
await connect(ConnectOptions(host: 'db.example.com', user: 'app', password: '…', database: 'shop'));
```

- **Logging in:** the password is proved by SCRAM-SHA-256 and never sent
  itself. Over TLS the proof is bound to the TLS session
  (SCRAM-SHA-256-PLUS). `token: '…'` logs in with an OpenID Connect
  identity token instead of the password.
- **TLS:** `tls: true` checks the server's certificate against the
  system's CAs, `tlsCa: 'ca.pem'` against your own CA.
  `tlsVerify: false` encrypts without checking the certificate.
  `tlsCert` and `tlsKey` (PEM files) send a client certificate; one that
  names the user logs it in without a password.
- **Unix socket:** a host starting with `/` is the server's Unix socket.
- **WebSocket:** `webSocket: 'wss://host:20039/ncp'` connects through the
  server's web front end. The URL may carry the login:
  `ws://user:password@host/ncp`.

Errors are `NucleusError`s: `code` is the SQLSTATE and `hint` says what
to do about it (or is null).

## Queries

- **Parameters:** `$1`, `$2`… take the values in the list, as the table
  above shows. `queryAll(sql)` returns every statement's result.
  `queryText(sql)` returns the values as the server writes them as text,
  together with the error that stopped the script, if any.
- **Large results:** `await db.cursor(sql, params, 1000)` reads the rows
  as they arrive. The server sends a batch at a time and waits until it
  is read. Read them with `next()`, `all()` or `stream()`. Closing the
  cursor early, or making the next call, stops the statement; stopped by
  the next call, its next read throws.

  > **Changed in 0.4.6.** A cursor stopped by another statement on its connection throws when read again; before, it ended as if every row had been read.
- **Many statements in one round trip:** `db.pipeline([Statement(sql,
  params), …])` returns each statement's `Result` or `NucleusError` in its
  place. `db.executeMany(sql, rows)` runs one statement for many rows,
  all or none, in one commit.
- **Bulk load:** `db.copy('COPY t FROM STDIN WITH (FORMAT csv)', data)`.
  The data is a `String`, bytes, or a `Stream` of byte chunks (a file's
  `openRead()`).

## Cancelling a statement

```dart
final stop = CancelToken();
Timer(const Duration(seconds: 5), stop.cancel);
await db.query('SELECT ...', const [], stop);   // throws: code 57014
```

The token cancels its own statement and no other of the connection's:
not sent yet, it is not sent; running, the server stops it, asked over a
connection of its own (protocol version 17); ended, nothing.  The
connection goes on.  A database in the app does so too; one in a page
and an older server cannot stop a statement that runs: it goes to its
end.

> **New in 0.4.8.** `CancelToken`, for `query` and `queryAll`.

## A pool

> **New in 0.4.7.** `Pool`, a pool of connections, as the Python driver's.

```dart
final pool = await Pool.open('nucleus://app:secret@db.internal/app', maxSize: 10);
await pool.query(r'INSERT INTO t VALUES ($1)', [1]);  // a connection for a statement
await pool.transaction((c) async {                    // … for a transaction
  await c.query('UPDATE t SET n = n + 1');
});
await pool.connection((c) async { /* … */ });         // … for the function
await pool.close();
```

`Pool.open` takes what `connectTo` does — a server's `nucleus://…` or
`ws://…`, or `file:…` / `:memory:`, a database the pool opens once and
closes with it, each connection a session of it; `Pool(() => …)` takes a
function.  Up to `maxSize` connections (10), `minSize` kept open (0).  A
connection given back is left as its login left it before it is lent
again: a cursor left unread stopped (read again, it throws), its
transaction rolled back, then `DISCARD ALL` (a server before 0.4.6:
`RESET ALL`, `RESET ROLE`, `UNSUBSCRIBE ALL`; `reset: false`: only the
rollback).  One that broke, or has lived `maxLifetime` (an hour), is
closed instead; one idle past `maxIdle` (10 minutes) beyond `minSize` is
closed when next seen.  A wait past `timeout` (30 s) throws `PoolTimeout`
(`53300`), a closed pool `PoolClosed`.  `acquire()` / `release(c)` lend
by hand; `stats()`.

## Documents, streams, queues, live queries

```dart
final people = db.collection('people'); // CREATE COLLECTION people
await people.insertOne({'name': 'ann', 'age': 34});
await people.find({'age': {r'$gte': 30}}, {'name': 1}, {'age': -1});
await people.updateMany({}, {r'$inc': {'age': 1}});

final events = db.streamOf('events'); // CREATE STREAM
await events.append({'name': 'signup'});
await events.process('mailer', (entries) async { … }); // exactly once, in a transaction

final jobs = db.queueOf('jobs'); // CREATE QUEUE
await jobs.add({'kind': 'resize'});
await jobs.process((task) async { … }); // finished, or failed into a retry

final live = await db.subscribe(r'SELECT * FROM todo WHERE done = $1', [false]);
live.rows; // the result now
await live.changes(timeoutMs: 30000); // the next commits' changes, applied to rows
```

There are also memories for AI agents (`remember`, `recall`, `forget`,
`forgetSubject`), a subject's key (`presentSubjectKey`,
`holdSubjectKey`), `waitStream`, `waitCommit`, and sync rounds
(`device.sync(server)`, `syncSettle`, `syncPending`).

## Encrypted columns

A column's values are encrypted and decrypted here, in the driver: the
server stores `bytea` ciphertext and never holds the key. A blind index
stored beside the ciphertext finds equal values (nucleus PLAN.md §M14.30
K5, DOCS.md §11). `master` is 32 bytes that the application keeps.

```dart
final key = ColumnKey(master, 'users.email');
await db.query(r'INSERT INTO users VALUES ($1, $2, $3)',
    [1, key.encrypt('ann@example.com'), key.blindIndex('ann@example.com')]);
final r = await db.query(r'SELECT email FROM users WHERE email_index = $1', [key.blindIndex('ann@example.com')]);
key.decrypt(r.rows[0][0] as Uint8List); // 'ann@example.com'
```

## Tests

`dart run test/nucleus_test.dart` runs the tests against a running server
(`NUCLEUS_HOST`, `NUCLEUS_PORT`), or with `NUCLEUS_URL=file:dir` on a
database in the process. They are the conformance cases every driver
passes (`test/suite.dart`, which also runs inside a Flutter app and in a
page). In nucleus's repository: `scripts/driver-tests.sh <nucleus> dart
dart-embedded dart-web`, which starts the server with TLS, a Unix
socket, a WebSocket, a directory and a token issuer; nucleus's
`examples/flutter` runs them in an app on a phone, a simulator or the
desktop (`flutter test integration_test`).

## Licence

The driver is MIT. The engine it bundles or downloads is nucleus's
database, AGPL-3.0-only with a permission to embed it (the repository's
[COPYRIGHT](https://github.com/davidsarosi92/nucleus/blob/main/COPYRIGHT)):
a closed app may carry it unmodified, app stores included, given its
notices and where its source is; a modified engine is under the AGPL
alone. The package's `LICENSE` holds both licences and the notices, so
Flutter's licence page (`showLicensePage`) shows them by itself.
