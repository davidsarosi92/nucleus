# nucleus-grpc

gRPC for [nucleus](https://github.com/davidsarosi92/nucleus) (PLAN.md
§M16.6b, D20): a front end, `grpc`, serving `nucleus.v1.Nucleus` over
HTTP/2 — statements and live queries in a session logged in as each
call's caller, with the database's privileges, row-level security and
statement budget.

```sh
nucleus server ./mydb --grpc        # 127.0.0.1:20040 (TLS with --tls-cert/--tls-key)
grpcurl -plaintext -import-path proto -proto nucleus/v1/nucleus.proto \
  -H "authorization: Basic $(printf nucleus:nucleus | base64)" \
  -d '{"sql": "SELECT id, title FROM posts WHERE id = $1", "params": [{"int_value": 7}]}' \
  127.0.0.1:20040 nucleus.v1.Nucleus/Query
```

The service is defined in [`proto/nucleus/v1/nucleus.proto`](proto/nucleus/v1/nucleus.proto)
— generate a client from it in any language gRPC has.

- **`Query`** — one statement and its parameters (`$1`, …): a server
  stream of `QueryReply`s, the columns (name and SQL type) in the first,
  rows in batches of about 64 KiB as the executor produces them — under
  the client's flow control, so a result never has to fit in memory —
  the command tag (`SELECT 3`, `INSERT 0 1`) in the last.  Values are
  protobuf's own where it has the type (`bool`, `int64`, `double`,
  `string`, `bytes`, null), the others (dates, decimals, vectors, …) as
  their text.
- **`Subscribe`** — a live query (over tables, or over a changefeed):
  a `Change` with the rows as they are (`snapshot`), then one per commit
  that changes them — `deleted` and `inserted` (an update one of each),
  `ts` the commit — until the call is cancelled.  A query over one
  table's rows is kept by its keys; a large batch comes in parts
  (`more`).
- **The caller** — the call's metadata, as at `/ncp`: `authorization`
  (`Basic` over TLS or from this machine, or `Bearer` with a token),
  `nucleus-database`, `nucleus-user` (a token's user, for the audit).
  The login is throttled and audited as any other.
- **Errors** are gRPC statuses by SQLSTATE (`42501` `PERMISSION_DENIED`,
  `42P01` `NOT_FOUND`, `23505` `ALREADY_EXISTS`, `40001` `ABORTED`,
  `57014` `DEADLINE_EXCEEDED`, `28…` `UNAUTHENTICATED`, …), the SQLSTATE
  itself in the trailer `nucleus-sqlstate`.  `grpc-timeout` is the
  statement's `statement_timeout`.
- **HTTP/2 of nucleus's own** (`nucleus-http-serve`'s `h2` and `hpack`):
  synchronous, no async runtime — a connection's calls run on its
  threads, an answer's frames written together; cleartext with prior
  knowledge, or TLS offering `h2` (ALPN).  Calls on one connection run
  at once (100 at most), each in its own session; a call done gives
  its session back for the connection's next call of the same login,
  logged in on again with every check (issue #28).

Measured on one machine (Rust clients that decode every row, `tonic` and
`nucleus-client`): a row by key 91.6 µs (`ncp` 27.2 µs), 1,000 rows 498
µs (315), 100,000 rows 22.3 ms (18.1).  A table's `Get` 105.7 µs
(`Query` 89.2 µs): a call reads its database's schema first, in the
session the connection's last call of the same login gave back (issue
#28); a table's `List` of 1,000 rows 722 µs (606).

- **A service per table** (`nucleus.tables.v1.<Table>Service`): `Get`,
  `List`, `Insert`, `Update`, `Delete`, `Watch` on the table's row
  message — a field per column, numbered as the column and never
  renumbered (a dropped column's number stays unused).  `nucleus codegen
  proto <db>` writes its `.proto`:

  ```sh
  nucleus codegen proto ./mydb --out tables.proto
  grpcurl -plaintext -H "authorization: Basic …" \
    -d '{"id": 7}' 127.0.0.1:20040 nucleus.tables.v1.PostsService/Get
  ```
- **Server reflection** (`grpc.reflection.v1`, `v1alpha`): `grpcurl
  list`, `describe` and calls without a `.proto` — the caller's
  database's tables described.

Not taken here: compression (`identity` only), client streaming (but
reflection's), gRPC-Web.

AGPL-3.0-only.
