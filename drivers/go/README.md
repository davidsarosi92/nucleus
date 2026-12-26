# The Go driver

`nucleus`: a nucleus server from Go (1.24+), over nucleus's own protocol.
An API of its own and a `database/sql` driver, with no dependencies
outside the standard library.

```sh
go get github.com/davidsarosi92/nucleus-go
```

```go
import "github.com/davidsarosi92/nucleus-go"

c, err := nucleus.Connect(ctx, "nucleus://user:password@host:20035/database")
defer c.Close()

_, err = c.Exec(ctx, "INSERT INTO t (id, name) VALUES ($1, $2)", 1, "Ann")

rows, err := c.Query(ctx, "SELECT id, name FROM t WHERE id < $1", 100)
defer rows.Close()
for rows.Next() {
	var id int
	var name string
	err = rows.Scan(&id, &name)
}
err = rows.Err() // a result cut short is an error, never a shorter result
```

`Connect(ctx, "")` reaches a local server as it starts (127.0.0.1:20035,
`nucleus` / `nucleus`); `ConnectConfig(ctx, &nucleus.Config{…})` takes the
same settings as a struct. A `Conn` is one session, for one goroutine at a
time; for a pool, use `database/sql`.

Rows are streamed, 1000 at a time (`QueryFetch` for another number): a
result of any size takes little memory, and what is not read is not
computed. Another statement on the connection stops an open result, whose
`Err` is then `ErrStopped`.

## database/sql

```go
import _ "github.com/davidsarosi92/nucleus-go"

db, err := sql.Open("nucleus", "nucleus://user:password@host/database")
err = db.QueryRow("SELECT tags FROM t WHERE id = $1", 1).Scan(nucleus.ScanInto(&tags))
```

- Parameters are `$1`, `$2`, …; every type below is one. `ScanInto` reads
  what `database/sql` does not itself: arrays into slices, json into
  structs and maps, vectors, `netip` types.
- `BeginTx` takes the isolation levels nucleus has (`LevelSnapshot` is
  `REPEATABLE READ`) and `ReadOnly`; others are refused.
- `DISCARD ALL` runs before a connection is used again, so no setting,
  role or live query of its last user reaches the next. `Config.SkipReset`
  saves that round trip where nothing of the kind is used.
- An open `Rows` in a transaction survives another statement there: its
  rows are read into memory then.
- `LastInsertId` is an error: use `INSERT … RETURNING id`.
- `sql.OpenDB(connector)` with `nucleus.NewConnector(cfg)` for a `Config`;
  `(*sql.Conn).Raw` gives a `*nucleus.DriverConn`, whose `Conn()` is the
  whole API for that function's time.

## Many statements, much data

```go
replies, err := c.Pipeline(ctx, []nucleus.Statement{{SQL: "…", Params: []any{1}}, …}) // no round trip each
n, err := c.ExecMany(ctx, "INSERT INTO t VALUES ($1, $2)", rows)                      // all or none
n, err := c.CopyIn(ctx, "COPY t FROM STDIN (FORMAT csv)", file)                        // an io.Reader
n, err := c.Load(ctx, "t", []string{"id", "name"}, rows)                               // as columns: the fastest
err := c.Transaction(ctx, func() error { … })                                          // an error or a panic rolls back
```

`QueryBatches` reads a result as columns: `batch.ColumnNamed("n").Int64s()`
is a whole column, its NULLs told by `IsNull`.

`Transaction` returns an error (`25P02`) when a statement in it had failed
and the function returned nil all the same: nothing was stored.

## Types

| SQL | read as | sent from |
|---|---|---|
| `boolean` | `bool` | `bool` |
| `smallint`, `integer`, `bigint` | `int16`, `int32`, `int64` | any integer |
| `real`, `double precision` | `float32`, `float64` | either |
| `numeric` | `Numeric` (exact) | `Numeric`, `*big.Int` |
| `text`, `character`, an enum | `string` | `string`, a type made of one |
| `bytea` | `[]byte` | `[]byte` |
| `date` | `Date` | `Date` |
| `time` | `Time` | `Time` |
| `timestamp` | `Timestamp` (a wall clock) | `Timestamp` |
| `timestamptz` | `time.Time`, in UTC | `time.Time` |
| `interval` | `Interval` | `Interval`, `time.Duration` |
| `uuid` | `UUID` | `UUID`, any `[16]byte`, a string |
| `inet`, `cidr` | `netip.Prefix`, `Cidr` | those, `netip.Addr`, `net.IP` |
| `json` | `json.RawMessage` | `JSON{v}`, a map, `D` (ordered) |
| `vector` | `[]float32` | `[]float32` |
| `sparsevec` | `SparseVector` | `SparseVector` |
| arrays | `[]any` | slices |
| another registered type | `Ext` | `Ext` |
| NULL | `nil` | `nil`, a nil pointer or slice, `sql.Null…` |

`Scan` converts where nothing is lost: a numeric into a `string` or
`float64`, a json into a struct, an array into a `[]string`, a value that
may be NULL into a pointer to a pointer. What does not fit is an error.
A `[]float32` is a vector; send an array of reals as `[]float64`.

## Errors

An error of the server's is a `*nucleus.Error`: `Code` (its SQLSTATE),
`Message`, `Hint`. `nucleus.ErrorCode(err)` gives the code of any error.
Failures of the connection have codes of class `08`.

## Cancellation

The context given to a call bounds it: when it ends, the server is told to
stop **that statement**, by its number, and the call returns an error for
which `errors.Is(err, context.DeadlineExceeded)` (or `Canceled`) holds. The
connection stays good. A cancellation that comes late, its statement
finished already, stops nothing — never the statement after it.

If the server does not end the statement within `Config.CancelTimeout`
(5 s), or its protocol is older than version 17 (before nucleus 0.4.8), the
connection is closed instead.

`c.CancelToken()` names the next statement, for `Cancel` from another
goroutine without a context's end.

## TLS and logging in

```
nucleus://user:password@host/db?tls=true                    the system's CAs
nucleus://user:password@host/db?tls_ca=/etc/nucleus/ca.pem   your own
nucleus://user@host/db?tls_ca=ca.pem&tls_cert=me.pem&tls_key=me.key
nucleus://host/db?tls=true&token=eyJ…                        an OpenID Connect token
nucleus://user:password@%2Ftmp%2Fnucleus.sock/db             a Unix socket
```

The password itself is never sent to a server that knows it: SCRAM-SHA-256
proves it, both ways, over TLS bound to the TLS session, so nobody in
between can pass the login on. A server that asks for the password
itself (a directory's user, LDAP) gets it over TLS only.
`tls_verify=false` takes any certificate: with it, a directory's password
or a token can reach whoever answers. `Config.TLSConfig` takes a
`*tls.Config` for what these do not cover.

## A cluster

```
nucleus://user:password@a:20035,b:20035,c:20035/db?target=primary
```

`target`: `primary` (the default), `any`, `replica`, `prefer-replica`;
`load_balance=true` tries the servers in a random order. After a failover
the connection finds the new primary by itself (`failover_timeout`, 30 s):

- a statement that was never sent, or was refused by a server no longer
  the primary, runs there;
- one that was under way fails (`08006`): whether it was done is unknown;
- a transaction block is lost: the statement that finds out fails, the
  next is refused (`08007`) rather than run outside the block.

`LastCommit` on the writer and `WaitCommit` on a replica read one's own
writes there.

## More

```go
live, err := c.Subscribe(ctx, "SELECT id, title FROM todo WHERE NOT done")
changes, err := live.Changes(ctx, 30*time.Second) // live.Rows() is the result now

people := c.Collection("people")
docs, err := people.Find(ctx, map[string]any{"age": map[string]any{"$gte": 30}}, nucleus.FindOptions{Limit: 10})

n, err := c.QueueOf("mail").Process(ctx, 10, 0, func(task nucleus.Entry) error { … })
n, err := c.StreamOf("events").Process(ctx, "billing", 100, time.Second, func(es []nucleus.Entry) error { … })

key, err := nucleus.NewColumnKey(master, "users.email") // the server never sees key or value
sealed, err := key.Encrypt("ann@example.com")
index, err := key.BlindIndex("ann@example.com") // WHERE email_index = $1
```

Not in this driver: the embedded database (`file:`, `:memory:`), the
WebSocket transport, sync, and the memory API of the Python and JavaScript
drivers (its SQL functions can be called).

## Tests

`go test ./...` runs what needs no server; `NUCLEUS_HOST` and
`NUCLEUS_PORT` name one for the rest (in nucleus's repository,
`scripts/driver-tests.sh` starts it).

MIT licensed.
