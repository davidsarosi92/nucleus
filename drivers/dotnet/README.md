# The .NET driver

`NucleusDB.Data`: [nucleus](https://github.com/davidsarosi92/nucleus) for
.NET 8 and later, as an ADO.NET provider over the database's own
protocol. Asynchronous down to the socket (and synchronous where you ask
for it), no dependencies.

```sh
dotnet add package NucleusDB.Data
```

The package is `NucleusDB.Data`, its namespace `Nucleus.Data`:

```csharp
using Nucleus.Data;

// One for the application's life: the database and its pool.
await using var db = new NucleusDataSource("Host=db.internal;Username=app;Password=…;Database=shop");

await using (var insert = db.CreateCommand("INSERT INTO t VALUES ($1, $2)", 1, 9.99m))
    await insert.ExecuteNonQueryAsync();

await using var c = await db.OpenConnectionAsync();
await using var select = c.CreateCommand("SELECT id, price FROM t WHERE price < @most");
select.Parameters.AddWithValue("most", 10m);
await using var r = await select.ExecuteReaderAsync();
while (await r.ReadAsync()) Console.WriteLine($"{r.GetInt32(0)}: {r.GetDecimal(1)}");
```

A connection string may be a URL too: `nucleus://app:secret@db.internal/shop`.
Without one it is `127.0.0.1:20035`, user, password and database
`nucleus`, as a server starts. Libraries that work over ADO.NET's
classes find them: `NucleusFactory` is the `DbProviderFactory`.

## Statements

- **Parameters** are `$1`, `$2`, … in their order, or `@name` where the
  parameters have names. A name in a string, a quoted identifier or a
  comment is left alone. There are input parameters only. (In C#, a
  `string[]` given alone to `CreateCommand` is its strings, one parameter
  each: cast it to `object` to send the array.)
- **Results are never cut short unseen.** The server sends a batch of rows
  (`Fetch Size`, 1000) and waits until they are read, so a result of any
  size takes a batch of memory. `Read` returns false after the last row
  only; an error, a cancellation or a lost connection on the way throws.
- **Several statements** in one text run in turn, each committed by
  itself outside a transaction; those after a failure do not run.
- **`NucleusBatch`** sends its commands without waiting for each reply,
  all or none: `DbException.BatchCommand` is the one that failed.
- **`ExecuteMany`** runs one statement for many rows, all or none.
- **Bulk load:** `Load` (`LoadAsync`) sends rows as columns, the fastest
  way in; `CopyIn` takes the text or CSV of a `COPY … FROM STDIN`.
- **One at a time:** while a reader is open its connection is busy.

```csharp
await c.ExecuteManyAsync("INSERT INTO t VALUES ($1, $2)", rows);
await c.LoadAsync("t", rows, ["id", "price"]);
await c.CopyInAsync("COPY t FROM STDIN WITH (FORMAT csv)", File.OpenRead("t.csv"));
```

Errors are `NucleusException`s: `SqlState` is the SQLSTATE, `Hint` says
what to do about it (or is null), `IsTransient` that the same again may
succeed.

## Transactions

```csharp
await using var tx = await c.BeginTransactionAsync(IsolationLevel.Serializable);
…
await tx.SaveAsync("before");
await tx.RollbackAsync("before");
await tx.CommitAsync();              // disposed without it: rolled back
```

Whatever runs on the connection is in its transaction; a command's
`Transaction` need not be set. Levels below `Serializable` run as
snapshot isolation. A conflict is `40001`: run the whole transaction
again. The commit of a transaction that had failed throws; it is never
taken for one that went through. `TransactionScope` is not supported:
opening a connection inside one throws, unless `Enlist=false`.

## Types

| nucleus | .NET |
|---|---|
| boolean | `bool` |
| smallint, integer, bigint | `short`, `int`, `long` |
| real, double precision | `float`, `double` |
| numeric | `decimal`; a value that no decimal holds exactly is a `NucleusNumeric`, never rounded |
| text, `char(n)` | `string` |
| enums | `string`; `GetFieldValue<TEnum>` too. An enum parameter is sent by its name, or its `[EnumMember(Value = …)]` |
| bytea | `byte[]` (also `ReadOnlyMemory<byte>`, `Stream`) |
| date, time | `DateOnly`, `TimeOnly` (24:00 as a `TimeSpan`) |
| timestamp | `DateTime` of no kind |
| timestamptz | `DateTimeOffset` in UTC; a `DateTime` parameter that is `Utc` or `Local` is one |
| interval | `NucleusInterval` (months, days, µs); `TimeSpan` where it has no months |
| uuid | `Guid` |
| inet, cidr | `NucleusInet` (`IPAddress` where it is a host), `IPNetwork` |
| json | `string`; `JsonNode`, `JsonDocument` and `JsonElement` by `GetFieldValue`, and as parameters. `NucleusJson(text)` sends a text as json |
| vector | `float[]` (also `ReadOnlyMemory<float>`) |
| sparsevec | `NucleusSparseVector` (dimensions, positions from 0, values) |
| arrays | arrays with elements that may be null: `int?[]`, `string[]`; `int[]` and `List<T>` by `GetFieldValue` |
| another registered type | `NucleusExt` (its name and binary form) |
| NULL | `DBNull` |

`GetFieldValue<T>` converts only without a loss. A date outside the years
1–9999 is an error (`22008`) for that value alone: the row's others and
the rows after it can be read. `NucleusParameter.NucleusDbType` (or
`DbType`) sends a value as another type.

## Connecting

| Key | Default | |
|---|---|---|
| `Host`, `Port` | `127.0.0.1`, `20035` | several: `a,b:20036,[::1]:20037`; one starting with `/` is a Unix socket |
| `Username`, `Password`, `Database` | `nucleus` | the database, or a branch's name |
| `Token` | | an OpenID Connect token to log in with instead of the password |
| `TLS` | on with a `TLS CA` or a `TLS Certificate` | |
| `TLS CA` | the system's | a PEM file of your own authority |
| `TLS Verify` | `true` | `false` encrypts without checking who the server is |
| `TLS Certificate`, `TLS Key`, `TLS Key Password` | | a client certificate (PEM); one that names the user logs it in |
| `Connect Timeout` | 10 | seconds, to connect and log in, and for a place in the pool |
| `Command Timeout` | 30 | seconds a call waits for the server (0: no limit) |
| `Cancellation Timeout` | 10 | seconds a cancelled statement has to end before its connection is closed |
| `Fetch Size` | 1000 | rows at a time (0: all at once) |
| `Target`, `Load Balance`, `Failover Timeout` | `Primary`, `false`, 30 | a cluster's, below |
| `Pooling`, `Maximum Pool Size`, … | `true`, 100 | the pool's, below |
| `Enlist` | `true` | `false`: open inside a `TransactionScope`, taking no part in it |
| `Persist Security Info` | `false` | `true`: `ConnectionString` keeps the password after opening |

The password is proved by SCRAM-SHA-256 and never sent. Over TLS the
proof is bound to the server's certificate (SCRAM-SHA-256-PLUS), so
nobody in between can pass it on. Only a user of a directory (LDAP) sends
the password itself, and only over TLS.

## Cancelling a statement

A `CancellationToken`, `NucleusCommand.Cancel()` from another thread, or
`CommandTimeout` running out: each asks the server, over a connection of
its own, to stop that statement by its number. Too late, it stops
nothing, and never the statement after it. The connection goes on.

- By a token: `OperationCanceledException`.
- By `Cancel()`: `NucleusException`, `57014`.
- By the time limit: `NucleusException`, `57014`, with a
  `TimeoutException` inside.

When the statement has not ended within `Cancellation Timeout`, or the
server is older than 0.4.8 and cannot be asked, the connection is closed.

## The pool

A closed connection's session goes back to its `NucleusDataSource`, or to
the pool that all the connections of one connection string share. It is
lent again as its login left it: a reader closed, a transaction rolled
back, `DISCARD ALL` run. One whose server is gone is found out before it
is lent.

`Minimum Pool Size` (0) and `Maximum Pool Size` (100) bound it. With all
of them lent, opening waits for `Connect Timeout`, then fails with
`53300`. `Connection Lifetime` (3600) and `Connection Idle Lifetime`
(600) are in seconds. `NucleusDataSource.Clear`,
`NucleusConnection.ClearPool` and `ClearAllPools` empty it;
`Pooling=false` does without.

## A cluster

```
Host=a:20035,b:20035,c:20035;Target=Primary
```

The connection settles on the server that `Target` names: `Primary`,
`Replica`, `PreferReplica` or `Any`, tried in their order, or in a random
one with `Load Balance=true`. When its server is gone, a connection looks
for the next one for up to `Failover Timeout` seconds:

- A statement that was running fails with `08006` (whether it ran is not
  known); the next one runs on the server found.
- A statement that was not sent, or that a former primary refused, runs
  there by itself.
- A transaction does not go on elsewhere: its next statements fail with
  `08007` until it is rolled back.

To read your own writes on a replica: `LastCommit` of the connection that
wrote, given to `WaitForCommitAsync` on the replica's.

## Live queries, streams, queues, documents

```csharp
await using var orders = await c.SubscribeAsync("SELECT id, state FROM orders WHERE shop = $1", [7]);
await foreach (var changes in orders.WithCancellation(stop))   // each commit's; orders.Rows is the result now
    foreach (var change in changes) Console.WriteLine($"{change.Diff:+0;-0} {change.Row[0]}");

await c.StreamOf("events").ProcessAsync("mailer", async entries => { … }, limit: 100, wait: TimeSpan.FromSeconds(30));
await c.QueueOf("jobs").ProcessAsync(async task => { … }, limit: 10);

var people = c.Collection("people");                           // MongoDB's requests, in JSON texts
await people.InsertOneAsync("""{"name": "Ann", "age": 34}""");
await people.FindAsync("""{"age": {"$gte": 30}}""", sort: """{"age": -1}""");
```

`ProcessAsync` does each entry or task exactly once: the work, on the same
connection, and the entry's end are one transaction.

## Encrypted columns

```csharp
var email = new NucleusColumnKey(master, "users.email");       // master: 32 bytes that you keep
insert.Parameters.AddWithValue(email.Encrypt("ann@example.com"));
insert.Parameters.AddWithValue(email.BlindIndex("ann@example.com"));  // for WHERE email_index = $1
var text = (string?)email.Decrypt(r.GetFieldValue<byte[]>(0));
```

The server stores the ciphertext and never has the key; every nucleus
driver reads the same format. `PresentSubjectKeyAsync` is for a sealed
table's rows whose key their user holds.

## Tests

`dotnet run -f net10.0 --project test/Nucleus.Data.Tests`, against the
server that `NUCLEUS_HOST` and `NUCLEUS_PORT` name; arguments choose tests
by a part of their names. `NUCLEUS_SOCKET`, `NUCLEUS_TLS_CA`,
`NUCLEUS_TLS_CERT` and `_KEY`, `NUCLEUS_LDAP_USER` and `_PASSWORD`,
`NUCLEUS_TOKEN`, `NUCLEUS_IMPOSTOR`, `NUCLEUS_VECTORS` and
`NUCLEUS_CLUSTER` turn on the tests that need them.

MIT licensed; the database itself is AGPL-3.0.
