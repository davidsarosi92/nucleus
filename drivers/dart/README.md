# The Dart and Flutter driver

`nucleus_db`: nucleus's own protocol in plain Dart (3.10+), with no
dependencies. It works on the Dart VM and in Flutter on Android, iOS,
macOS, Windows and Linux. The database inside the app (the embedded
engine), the web, and Hive-like boxes are the next steps of nucleus
PLAN.md §M14.36.

```dart
import 'package:nucleus_db/nucleus_db.dart';

final db = await connect(); // 127.0.0.1:20035, nucleus / nucleus
await db.query(r'INSERT INTO t VALUES ($1, $2)', [1, Decimal.parse('9.99')]);
for (final r in (await db.query('SELECT * FROM t')).records()) print(r);
await db.transaction((tx) => tx.query('UPDATE t SET n = n + 1'));
await db.close();
```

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
  cursor early, or making the next call, stops the statement.
- **Many statements in one round trip:** `db.pipeline([Statement(sql,
  params), …])` returns each statement's `Result` or `NucleusError` in its
  place. `db.executeMany(sql, rows)` runs one statement for many rows,
  all or none, in one commit.
- **Bulk load:** `db.copy('COPY t FROM STDIN WITH (FORMAT csv)', data)`.
  The data is a `String`, bytes, or a `Stream` of byte chunks (a file's
  `openRead()`).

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
(`NUCLEUS_HOST`, `NUCLEUS_PORT`). They are the conformance cases every
driver passes. In nucleus's repository they run with
`scripts/driver-tests.sh <nucleus> dart`, which starts the server with
TLS, a Unix socket, a WebSocket, a directory and a token issuer.

MIT licensed (`LICENSE`).
