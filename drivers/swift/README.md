# The Swift driver

A Swift package (iOS 15+, macOS 12+, Linux) over the C driver, compiled
as it is.  Two products:

- **`Nucleus`** connects to a server.
- **`NucleusEmbedded`** opens a database inside the app — the engine as a
  static library in `NucleusEmbedded.xcframework` (nucleus PLAN.md
  §M14.23).  `build-xcframework.sh` makes it; without it the package has
  `Nucleus` alone.

**Free to use in closed programs too:** the driver is MIT, and the embedded
engine (AGPL-3.0) may be built unmodified into any program ([Licence](#licence)).

```swift
import Nucleus

let db = try Connection.connect()          // 127.0.0.1:20035, nucleus / nucleus
try db.execute("CREATE TABLE t (id bigint PRIMARY KEY, price numeric(10,2))")
try db.execute("INSERT INTO t VALUES ($1, $2)", [1, .numeric(Numeric("9.99")!)])
for row in try db.query("SELECT * FROM t").rows { print(row["id"]!, row["price"]!) }
try db.transaction { try db.execute("UPDATE t SET price = price * 2") }
```

In an app, a database of its own (kept in Application Support):

```swift
import NucleusEmbedded

let database = try Database.open(named: "notes")   // or Database.open(path), Database.open(":memory:")
let db = try database.connect()                    // a Connection, as above
```

Values are `Value`, an enum with literals: `null`, `bool`, `int` (Int64),
`int32`, `int16`, `double`, `float`, `text`, `numeric` (`Numeric`, its
exact text), `bytes` (`Data`), `date(year:month:day:)`, `time` (µs since
midnight), `timestamp` and `timestamptz` (`Date`),
`interval(months:days:micros:)`, `uuid` (`UUID`), `inet`, `cidr`,
`array`, `vector` (`[Float]`), `sparsevec(dimensions:indices:values:)`,
`json` (its text, for `JSONDecoder`), `ext(type:data:)` (another registered type).  `query` returns a
`QueryResult` (`columns`, `rows`, `command`, `count`; a `Row` by
position or column name); also `execute`, `executeMany`, `pipeline`,
`cursor(sql, params, fetch:)` (`next()`, `all()`; stopped by the next
query, it throws when read again — 0.4.6, it ended before), `copy(sql, text:)` /
`copy(sql, data:)`, `status`, `serverVersion`, `close()`.  Errors are
`NucleusError` with `code` (SQLSTATE), `message` and `hint`.

**Under a key.** With `encryptionKey` everything the database writes to its
directory is encrypted: a new one is made under the key (32 bytes), an
existing one opens with its own alone.  The error's `code` says what is wrong with a
key: `28000` one is needed, `28P01` another is, `55000` the database is not
encrypted.  Keep the key safe and apart: without it the data is lost.
`BACKUP` of it asks for a key of its own, `Database.setBackupKey(key)`.

```swift
let database = try Database.open(named: "notes", encryptionKey: key)   // Data, 32 bytes: from the Keychain
```

> **New in 0.5.5.** `encryptionKey` and `Database.setBackupKey`, in the package's 0.2.5.

## Installing

In Xcode: *File › Add Package Dependencies…*, with
`https://github.com/davidsarosi92/nucleus-swift`.  In a `Package.swift`:

```swift
.package(url: "https://github.com/davidsarosi92/nucleus-swift", from: "0.2.4")
// …and in the target's dependencies, one or both:
.product(name: "Nucleus", package: "nucleus-swift"),
.product(name: "NucleusEmbedded", package: "nucleus-swift"),
```

## TLS

```swift
let db = try Connection.connect(host: "db.example.com", tls: TLS())
```

`TLS()` checks the server's certificate against the CAs the system
trusts, and that it names the host; `TLS(ca: pem)` against CAs of your
own (PEM text); `TLS(verify: false)` not at all, for trying things out.
A certificate of the client's own logs in without a password, if the
server accepts its CA: `TLS(identity: try TLS.identity(pkcs12: data,
password: "…"))`, or a `SecIdentity` from the keychain.  TLS 1.3 or 1.2,
by the system's Network framework, so nothing is linked in; the login is
bound to the session (SCRAM-SHA-256-PLUS).  It holds for each of
`hosts`, a connection made anew after a failover, and a cancellation.
Not on Linux: connecting with it throws there.

Apple's rules for certificates apply to your own CA's too: the host in
`subjectAltName`, `serverAuth` among the extended key usages, at most 825
days valid.

> **New in 0.5.0.** TLS: `connect(…, tls:)`.

## Cancelling a statement

```swift
let token = db.cancelToken()                      // of the next statement
DispatchQueue.global().asyncAfter(deadline: .now() + 5) { try? token?.cancel() }
try db.query("SELECT ...")                        // throws NucleusError, code 57014
```

It names that one alone: late, it stops nothing — never the
statement after it — and early, the statement ends as it starts.  The
server answers over a connection of its own (protocol version 17; nil
from an older server), the statement ends with `57014`, and the
connection goes on.  On a database in the app as on a server.

> **New in 0.4.8.** `Connection.cancelToken()`.

## Building the engine for iOS

```sh
rustup target add aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios
drivers/swift/build-xcframework.sh        # ARCHS="arm64" for Apple silicon only
```

The script builds the embedded edition (LTO, one codegen unit, without
the model modules) for iOS, the simulator and macOS, makes the
XCFramework and checks the size budget: what the engine adds to an iOS
app on arm64, linked and stripped, at most 20 MiB.

## Tests

`swift test --package-path drivers/swift` with a server (`NUCLEUS_PORT`,
`NUCLEUS_HOST`; `scripts/driver-tests.sh … swift` starts one): the
conformance cases every driver passes.  With the XCFramework, the same
cases on a database in the process too — in memory and in a directory —
also on the iOS simulator:

```sh
cd drivers/swift && xcodebuild test -scheme Nucleus-Package \
  -destination "platform=iOS Simulator,name=iPhone 16"
```

## Encrypted columns

A column's values encrypted here and decrypted here: the server stores
`bytea` ciphertext and never holds the key; a blind index beside it finds
equal values (nucleus PLAN.md §M14.30 K5, DOCS.md §11 — what it leaves
visible is said there).  `master` is 32 bytes the application keeps.

```swift
let key = ColumnKey(master: master, name: "users.email")
try db.query("INSERT INTO users VALUES ($1, $2, $3)",
             [1, .bytes(try key.encrypt(.text("ann@example.com"))), .bytes(key.blindIndex(.text("ann@example.com")))])
let row = try db.query("SELECT email FROM users WHERE email_index = $1",
                       [.bytes(key.blindIndex(.text("ann@example.com")))]).rows[0]
if case .bytes(let sealed) = row[0] { print(try key.decrypt(sealed)) }   // .text("ann@example.com")
```

A sealed table's rows whose key their user holds: `try db.presentSubjectKey(subject, secret: secret)`.

## Documents

A collection's documents by MongoDB's requests (`CREATE COLLECTION`;
nucleus DOCS.md §8.41, §10 *Documents*), in the connection's transaction:

```swift
let people = db.collection("people")
try people.insertOne(#"{"name": "ann", "age": 34}"#)
let found = try people.find(#"{"age": {"$gte": 30}}"#, FindOptions(sort: #"{"age": -1}"#, limit: 10))
try people.updateOne(#"{"name": "ann"}"#, #"{"$inc": {"age": 1}}"#, upsert: true)
```

## Streams

A stream's entries (`CREATE STREAM`; nucleus DOCS.md §8.43): appended in a
transaction, numbered by its commit; a consumer group's next batch
handled exactly once — the work's writes and the group's position
committed together, a conflict with another consumer run again; a wait
for the next entry that holds no transaction on the server:

```swift
let jobs = db.streamOf("jobs")
try jobs.append(["name": .text("resize"), "image": .int(42)])
try jobs.process("workers", limit: 100, timeoutMs: 30000) { entries in   // seq first
    for e in entries { try db.query("INSERT INTO done VALUES ($1)", [e[0]]) }
}                                                                          // entries processed
_ = try jobs.wait(after: 0, timeoutMs: 1000)                               // the newest seq
```

## Task queues

A task queue's tasks (`CREATE QUEUE`; nucleus DOCS.md §8.45): added (a
row), taken under a lease, each done exactly once — the work's writes and
the task's `FINISH` committed together; a task whose work fails is failed
into a retry after the backoff or, past its attempts, a dead letter; one
whose lease ran out while it worked is left to the worker that took it
again:

```swift
let jobs = db.queueOf("jobs")
try jobs.add(["kind": .text("resize")])           // its id
try jobs.process(limit: 10) { task in             // a row: id, attempt, the columns
    try db.query("INSERT INTO thumbnails VALUES ($1)", [task[0]])
}                                                 // tasks finished
let task = try jobs.take(leaseMs: 60000)[0]       // or by hand: take, then
try jobs.fail(task, error: "timeout")             // finish(task) / fail(...): "retry" | "dead"
```

## Live queries

A query's result kept as the commits change it (nucleus DOCS.md §8.47):

```swift
let s = try db.subscribe("SELECT id, title FROM tasks WHERE done = $1", [.bool(false)])
for change in try s.changes(timeoutMs: 30000) { print(change.diff, change.row) } // +1 came, -1 went
print(s.rows)  // kept on this side
try s.close()
```

## Sync

A `NucleusEmbedded` database as a device that holds a server's rows and
writes them offline (nucleus DOCS.md §8.48):

```swift
try device.query("SYNC SHAPE mine AS SELECT * FROM todos WHERE list = 1")
try device.sync(with: server)        // one round; waitMs: 30000 waits for a change
try device.query("UPDATE todos SET done = true WHERE id = 1")  // offline too
try device.syncSettle(with: server)  // rounds until nothing is left to send
```

## A cluster

Several servers named, the one wanted found among them by the role each
says it has (protocol version 12), and found again after a failover:

```swift
let db = try Connection.connect(host: "db1", hosts: "db2:20035,db3:20035", target: "primary")
let reader = try Connection.connect(host: "db1", hosts: "db2:20035,db3:20035", target: "prefer-replica")
_ = try reader.waitCommit(db.lastCommit, timeoutMs: 5000)   // true: the replica has it
```

`role`, `serverPort`; `loadBalance: true` shuffles the servers first.  Outside a transaction block, a statement a former primary refused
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

The driver: MIT — see [LICENSE](LICENSE).  `NucleusEmbedded` (its XCFramework) is the database,
AGPL-3.0-only with a permission to embed it (the repository's [COPYRIGHT](https://github.com/davidsarosi92/nucleus/blob/main/COPYRIGHT)):
a closed program may carry it unmodified, given its notices and where its
source is; a modified engine is under the AGPL alone.  A program that only
reaches a nucleus server needs neither.
