# The Java driver

> **Changed in 0.4.0.** The package and the Maven group are
> `org.nucleusdb` (`org.nucleusdb:nucleus-client`); they were
> `io.github.davidsarosi92.nucleus` and `io.github.davidsarosi92`.

Plain Java 17+, no dependencies (`pom.xml` for Maven users; the classes
also compile with `javac` alone).

```java
try (NucleusClient db = NucleusClient.connect(new Config())) {   // 127.0.0.1:20035, nucleus / nucleus
    db.query("INSERT INTO t VALUES ($1, $2)", 1, new BigDecimal("9.99"));
    for (var r : db.query("SELECT * FROM t").records()) System.out.println(r);
    db.transaction(tx -> tx.query("UPDATE t SET n = n + 1"));
}
```

> **Changed in 0.4.6.** A cursor (`NucleusClient.cursor`) stopped by another statement on its connection throws when read again; before, it ended as if every row had been read.

Types: `Boolean`, `Short` (smallint), `Integer` (integer), `Long`
(bigint), `Float` (real), `Double`, `BigDecimal`, `String` (text,
`char(n)`, enums), `byte[]` (bytea), `LocalDate`, `LocalTime` (time;
24:00:00 as `LocalTime.MAX`), `LocalDateTime` (timestamp), `OffsetDateTime`
(timestamptz, UTC), `Interval` (and `Duration` as a parameter), `Inet` and
`Cidr` (an `InetAddress` and a mask length; an `InetAddress` as a
parameter is a host), `UUID`, `float[]` (vector), `SparseVector` (sparsevec: dimensions, 0-based positions and values), `Json` (json: its text — the driver brings no JSON library), `List`, `null`; another registered type is
`Ext` (its name and binary form).  Protocol version 4: the password is
proved by SCRAM-SHA-256, never sent.  TLS: `new Config().tls(true)`
(Java's CAs), `.tlsCa(Path.of("ca.pem"))`, `.tlsVerify(false)`
(encrypted, unverified), `.tlsCertificate(cert, key)` for a client
certificate (a PKCS #8 key); `.token(…)` for an identity token instead of
the password.  Errors are
`NucleusException` with `code()` (SQLSTATE) and `hint()` (what to do about
it, or null).  Large results stream (protocol version 6): `try
(NucleusClient.Cursor rows = db.cursor(1000, sql, params…)) { for (var row
: rows) … }` reads them as they arrive, the server sending a batch at a
time and waiting until it is read; closing early (or the next query)
stops the statement — stopped by the next query, its next `hasNext`
throws (a JDBC `ResultSet` streamed by a fetch size is read in first
instead).  Columnar results (protocol version 7): `try
(NucleusClient.Batches bs = db.batches(65536, sql, params…)) { for (var b :
bs) b.column("x").ints() … }` — each column a buffer read in place
(`ints()`, `longs()`, `doubles()`, …; text as `bytes()` and `offset(i)`),
with `isNull(i)` and `get(i)`.  Bulk load: `db.load("t", Map.of("id", new
int[] {…}, "name", List.of(…)))` (or rows) as columnar batches in one
`COPY` — primitive arrays of the column's width sent as they are — and
`db.copy("COPY t FROM STDIN WITH (FORMAT csv)", inputStream)`.  Many
statements in one round trip: `db.pipeline(List.of(new Statement(sql,
params…), …))` (each one's `Reply`: its result or its error); one
statement for many rows, all or none, one commit for all:
`db.executeMany(sql, rows)`.  Tests:
`NucleusTest` (a plain
main); example: `examples/java/Quickstart.java`.
Types from your schema: `nucleus codegen java <db> --package com.example
--out Schema.java` writes a record per table with its `SELECT` and
`fromRow(row)` (DOCS §8.37).

## Cancelling a statement

```java
NucleusClient.CancelToken token = db.cancelToken();   // of the next statement
timer.schedule(token::cancel, 5, TimeUnit.SECONDS);   // from another thread
db.query("SELECT ...");                               // NucleusException, code 57014
```

It names that one alone: late, it stops nothing — never the
statement after it — and early, the statement ends as it starts.  The
server answers over a connection of its own (protocol version 17;
null from an
older server), the statement ends with `57014`, and the connection goes on.  JDBC's `Statement.cancel()` does it for that
`Statement`'s execution (a batch is not cancelled).

A connection over streams of yours has no token unless it can make
another: `NucleusClient.connect(dialer, config)`.

> **New in 0.4.8.** `cancelToken()`, `connect(dialer, config)`, and JDBC's `Statement.cancel()`, which threw before.

## Encrypted columns

A column's values encrypted here and decrypted here: the server stores
`bytea` ciphertext and never holds the key; a blind index beside it finds
equal values (nucleus PLAN.md §M14.30 K5, DOCS.md §11 — what it leaves
visible is said there).  `master` is 32 bytes the application keeps.

```java
ColumnKey key = new ColumnKey(master, "users.email");
db.query("INSERT INTO users VALUES ($1, $2, $3)", 1L, key.encrypt("ann@example.com"),
        key.blindIndex("ann@example.com"));
var rows = db.query("SELECT email FROM users WHERE email_index = $1", key.blindIndex("ann@example.com")).rows();
key.decrypt((byte[]) rows.get(0).get(0));   // "ann@example.com"
```

A sealed table's rows whose key their user holds: `db.presentSubjectKey(subject, secret)`.

## Documents

A collection's documents by MongoDB's requests (`CREATE COLLECTION`;
nucleus DOCS.md §8.41, §10 *Documents*), in the connection's transaction:

```java
DocumentCollection people = db.collection("people");
people.insertOne("{\"name\": \"ann\", \"age\": 34}");          // its _id
List<Json> found = people.find("{\"age\": {\"$gte\": 30}}", "{\"name\": 1}", "{\"age\": -1}", 0, 10);
people.updateOne("{\"name\": \"ann\"}", "{\"$inc\": {\"age\": 1}}", true);
people.deleteMany("{\"age\": {\"$lt\": 18}}");
```

## Streams

A stream's entries (`CREATE STREAM`; nucleus DOCS.md §8.43): appended in a
transaction, numbered by its commit; a consumer group's next batch
handled exactly once — the work's writes and the group's position
committed together, a conflict with another consumer run again; a wait
for the next entry that holds no transaction on the server:

```java
StreamOf jobs = db.streamOf("jobs");
jobs.append(Map.of("name", "resize", "image", 42L));
jobs.process("workers", 100, 30000, entries -> {     // maps, seq first
    for (var e : entries) db.query("INSERT INTO done VALUES ($1)", e.get("seq"));
});                                                   // entries processed
jobs.await(0, 1000);                                  // the newest seq
```

## Task queues

A task queue's tasks (`CREATE QUEUE`; nucleus DOCS.md §8.45): added (a
row), taken under a lease, each done exactly once — the work's writes and
the task's `FINISH` committed together; a task whose work fails is failed
into a retry after the backoff or, past its attempts, a dead letter; one
whose lease ran out while it worked is left to the worker that took it
again:

```java
QueueOf jobs = db.queueOf("jobs");
jobs.add(Map.of("kind", "resize"));             // its id
jobs.process(10, null, task ->                  // id, attempt, the columns
        db.query("INSERT INTO thumbnails VALUES ($1)", task.get("id")));
Map<String, Object> task = jobs.take(1, 60_000).get(0);   // or by hand
jobs.fail(task, "timeout", null);               // finish(task) / fail(...): "retry" | "dead"
```

## Live queries

A query's result kept as the commits change it (nucleus DOCS.md §8.47):

```java
try (Subscription s = db.subscribe("SELECT id, title FROM tasks WHERE done = $1", false)) {
    System.out.println(s.rows());                // the result now
    for (Subscription.Change c : s.changes(30_000)) {
        System.out.println(c.diff() + " " + c.row()); // +1 came, -1 went
    }
}
```

## Sync

A database in the app (Android's edition) as a device that holds a
server's rows and writes them offline (nucleus DOCS.md §8.48):

```java
device.query("SYNC SHAPE mine AS SELECT * FROM todos WHERE list = 1");
device.sync(server);                 // one round; sync(server, 30000) waits for a change
device.query("UPDATE todos SET done = true WHERE id = 1");   // offline too
device.syncSettle(server, 10);       // rounds until nothing is left to send
```

## A cluster

Several servers named, the one wanted found among them by the role each
says it has (protocol version 12), and found again after a failover:

```java
Config cfg = new Config().host("db1").hosts("db2:20035,db3:20035")   // tried after host, in turn
        .target("primary");                // or "any", "replica", "prefer-replica"
NucleusClient db = NucleusClient.connect(cfg);
long token = db.lastCommit();              // the newest commit seen
NucleusClient reader = NucleusClient.connect(new Config().host("db1")
        .hosts("db2:20035,db3:20035").target("prefer-replica"));
reader.waitCommit(token, 5000);            // true: the replica has it
```

`role()`, `serverHost()`, `serverPort()`, `reconnect()`;
`loadBalance(true)` shuffles the servers first.  Outside a transaction block, a statement a former primary refused
(`25006`) or one not sent because the connection had closed runs again on
the primary found anew (looked for up to the failover timeout, 30 s);
one whose connection died while it ran fails with `08006` (its outcome
unknown) and the next statement connects anew.  Inside a transaction
block the transaction went with the connection: the next statement is
refused with `08007` — a `ROLLBACK` passes — and the one after runs on
the new primary.  What the session set (`SET`, prepared statements) does
not come along; the commit token does (nucleus DOCS.md §9 "Clients of a
cluster").

## JDBC

> **New in 0.4.0.** The driver is a JDBC 4.2 driver too:
> `org.nucleusdb.jdbc.NucleusDriver`, URLs `jdbc:nucleus://…`.

The same jar, still without dependencies; `DriverManager` finds it by
itself (`META-INF/services/java.sql.Driver`), and
`org.nucleusdb.jdbc.NucleusDataSource` is a `DataSource` for pools.

```java
try (Connection c = DriverManager.getConnection("jdbc:nucleus://127.0.0.1:20035/nucleus", "nucleus", "nucleus");
     PreparedStatement ps = c.prepareStatement("SELECT id, name FROM t WHERE id > ?")) {
    ps.setInt(1, 10);
    try (ResultSet rs = ps.executeQuery()) {
        while (rs.next()) System.out.println(rs.getInt(1) + " " + rs.getString("name"));
    }
}
```

The URL: `jdbc:nucleus://host[:port][,host2[:port]…]/database[?key=value&…]`;
the keys (or `Properties` of the same names): `user`, `password`, `token`,
`tls` (or `ssl`), `tlsCa` (or `sslrootcert`), `tlsVerify`, `tlsCert` and
`tlsKey`, `target` and `loadBalance` (a cluster, as above), `timeout`
(milliseconds to connect), `applicationName`, `timeZone` — the session's zone,
the JVM's by default (`server` keeps the server's).

What it does as pgjdbc does, so that tools written for PostgreSQL's
driver find their way: `?` parameters (`??` a question mark) and the
JDBC escapes (`{d '…'}`, `{ts '…'}`, `{fn …}`, `{oj …}`, `{escape …}`);
auto-commit off begins a transaction at the first statement after a
commit; savepoints; isolation `READ COMMITTED` / `REPEATABLE READ` /
`SERIALIZABLE` and read-only; generated keys (`RETURNING`); batches sent
in one round trip; a `java.sql.Timestamp` parameter sent with its offset
(a `timestamptz` takes the instant, a `timestamp` the wall clock); a fetch
size streaming a result with auto-commit off; `setQueryTimeout`
(`statement_timeout`).  SQLSTATEs map to `SQLException` subclasses
(`23xxx` integrity, `40001` and `40P01` `SQLTransactionRollbackException`
— run the transaction again —, `42xxx` syntax, `08xxx` connection).
`DatabaseMetaData` reads `nc_catalog` (tables, columns, keys, indexes,
types).  `connection.unwrap(NucleusClient.class)` gives the driver's own
client — documents, streams, queues, live queries, sync.  Not in the
Android library (Android's `java.sql` lacks parts of it).

### Spring Boot, Hibernate, JPA

[`org.nucleusdb:nucleus-hibernate`](../hibernate) is Hibernate's dialect
for nucleus; with it Hibernate ORM, JPA and Spring Data JPA work on
nucleus (Spring Boot 3.5 and 4).  Spring Boot needs the driver's class
named, as it does not know the URL:

```properties
spring.datasource.url=jdbc:nucleus://127.0.0.1:20035/nucleus
spring.datasource.driver-class-name=org.nucleusdb.jdbc.NucleusDriver
spring.datasource.username=nucleus
spring.datasource.password=nucleus
```

Plain JDBC tools (Spring's `JdbcTemplate`, jOOQ in its PostgreSQL
dialect, Flyway's plain SQL migrations, HikariCP) take the driver as any
other.

## Licence

MIT — see [LICENSE](LICENSE).  The database itself is AGPL-3.0-only; a
program that reaches a nucleus server through this driver is not bound by
it (the repository's [COPYRIGHT](../../COPYRIGHT)).
