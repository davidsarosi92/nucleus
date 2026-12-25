# libnucleus — the C driver

> **Changed in 0.4.6.** A cursor stopped by another statement on its connection gives -1 (an error) from `nc_cursor_next`; before, 0, as if every row had been read.

C99, no dependencies (POSIX sockets; Winsock on Windows — not yet tested in
CI).  `nucleus.h` documents the API: `nc_connect`, `nc_query` (the last
statement's result, or NULL with an `nc_error` holding the SQLSTATE, the message and the
hint),
`nc_value_at`, `nc_format`, `nc_close`.  Values are `nc_value` (numeric as a
128-bit mantissa and scale, dates as days and timestamps as µs since
2000-01-01, `uuid` as an `nc_uuid` of 16 bytes — `nc_uuid_value`,
`nc_uuid_parse` —, `vector` as `NC_VECTOR` (a `float` pointer and the
dimensions; `nc_vector`), `sparsevec` as `NC_SPARSEVEC` (`as.sparse`: the
dimensions, the 0-based positions and values, their count; `nc_sparsevec`),
`json` as `NC_JSON` (its text in `as.text`; `nc_json`)
and another registered type as `NC_EXT`, its name and
binary form; `nc_column_type_name` names a registered column type or an
enum).  Protocol version 3: `NC_SMALLINT` and `NC_INTEGER` (`as.integer`),
`NC_REAL` (`as.real4`), `NC_BYTEA` (a pointer and length), `NC_TIME` (µs
since midnight), `NC_INET` / `NC_CIDR` (family, mask length, address;
`nc_inet_parse`); `NC_CHAR` and `NC_ENUM` columns hold text values.
Protocol version 4: `nc_connect` proves the password by SCRAM-SHA-256
(with the driver's own SHA-256, HMAC, PBKDF2 and base64) and never sends
it; a server that cannot sign the exchange is refused (`08006`).  TLS
in a build with OpenSSL (`make TLS=openssl`, which defines
`NC_WITH_OPENSSL`; link with `pkg-config --libs openssl`): `cfg.tls = 1`
checks the server against the system's CAs, `cfg.tls_ca` against a PEM
file, `cfg.tls_no_verify = 1` not at all; `cfg.tls_cert` / `tls_key`
show a client certificate; `nc_tls_supported()` says whether the build
can.  Another library's TLS, or a tunnel: `cfg.dial` opens each
transport (`nc_dialed`: how to send and receive, whether it is encrypted,
its channel binding), for `hosts`, a failover and a cancellation too (new
in nucleus 0.5.0; the Swift driver's is Apple's).  `cfg.token` logs in with an OpenID Connect identity token instead of
the password.  Large results stream (protocol version 6):
`nc_cursor_open(db, sql, params, n, fetch, &err)`, then `nc_cursor_next`
(1 a row — row 0 of `nc_cursor_result` —, 0 the end, -1 an error), and
`nc_cursor_close`; the server sends `fetch` rows at a time and waits until
they are read, and closing early (`nc_cursor_stop`, `nc_cursor_close`, or
the next query) stops the statement — stopped by the next query (or the
connection closed), its next `nc_cursor_next` is -1 with that error.  Columnar results (protocol version
7): `nc_batches_open(db, sql, params, n, rows, &err)`, then
`nc_cursor_next` a batch at a time; `nc_batch_rows`, `nc_batch_data`
(a pointer to a column's values: `int32_t *`, `double *`, …),
`nc_batch_offsets` and `nc_batch_validity` point into the batch.  Bulk
load: `nc_copy(db, "COPY t FROM STDIN", data, len, &err)`, or
`nc_copy_start` / `nc_copy_write` (pieces of any size) / `nc_copy_end` —
text or CSV, as the statement says.  Many statements in one round trip:
`nc_pipeline(db, stmts, n, results, errors, &err)` (`nc_statement`s;
each one's result, or NULL and its error); one statement for many rows,
all or none, one commit for all: `nc_execute_many(db, sql, rows, nrows,
nparams, &err)`.

```sh
make                # build/libnucleus.a
make test           # build/test_nucleus (needs a running server)
```

Or compile `nucleus.c` into your program.  Example: `examples/c/quickstart.c`.

## Cancelling a statement

```c
nc_cancel_token *t = nc_cancel_token_new(db);   /* of the next statement */
/* another thread: */ nc_cancel(t, &err);       /* 1 stopped, 0 it had ended, -1 err */
r = nc_query(db, "SELECT ...", NULL, 0, &err);  /* NULL, err.code 57014 */
nc_cancel_token_free(t);
```

It names that one alone: late, it stops nothing — never the
statement after it — and early, the statement ends as it starts.  The
server answers over a connection of its own (protocol version 17; no
token, NULL, from an older server), the statement ends with `57014`, and
the connection goes on.  On a connection of `nc_connect_io`'s, whose
transport is yours, give the second one to `nc_cancel_io(t, &io, &err)`.

> **New in 0.4.8.** `nc_cancel_token_new`, `nc_cancel`, `nc_cancel_io`, `nc_cancel_token_free`.

## Encrypted columns

A column's values encrypted here and decrypted here: the server stores
`bytea` ciphertext and never holds the key; a blind index beside it finds
equal values (nucleus PLAN.md §M14.30 K5, DOCS.md §11 — what it leaves
visible is said there).  `master` is 32 bytes the application keeps.

```c
nc_column_key k;
uint8_t sealed[15 + NC_COLUMN_OVERHEAD], index[NC_BLIND_INDEX_LEN];
nc_column_key_init(&k, master, "users.email");
nc_encrypt(&k, NC_PLAIN_TEXT, "ann@example.com", 15, NULL, sealed);   /* a bytea to send */
nc_blind_index(&k, NC_PLAIN_TEXT, "ann@example.com", 15, index);     /* WHERE email_index = $1 */
/* back: nc_decrypt(&k, v->as.bytes.ptr, v->as.bytes.len, &type, out, &len) */
```

A sealed table's rows whose key their user holds: `nc_present_subject_key(db, subject, secret, &err)`.

## Documents

A collection's documents by MongoDB's requests (`CREATE COLLECTION`;
nucleus DOCS.md §8.41, §10 *Documents*), in the connection's transaction:

```c
nc_document_request q = {0};
q.op = NC_DOC_FIND;
q.collection = "people";
q.filter = "{\"age\": {\"$gte\": 30}}";
q.sort = "{\"age\": -1}";
q.limit = 10;
nc_result *r = nc_document(db, &q, &err);   /* rows of one json column, doc */
```

## Streams

A stream's entries (`CREATE STREAM`; nucleus DOCS.md §8.43): appended in a
transaction, numbered by its commit; a consumer group's next batch
handled exactly once — the work's writes and the group's position
committed together, a conflict with another consumer run again; a wait
for the next entry that holds no transaction on the server:

```c
static int work(nc_conn *db, const nc_result *entries, void *arg) {
    /* seq first; the writes on db; 0 commits them with the position */
    return 0;
}
/* ... */
int64_t n = nc_stream_process(db, "jobs", "workers", 100, 30000, work, NULL, &err);
int64_t newest = nc_wait_stream(db, "jobs", 0, 1000, &err);
```

## Task queues

A task queue's tasks (`CREATE QUEUE`; nucleus DOCS.md §8.45): added (a
row), taken under a lease, each done exactly once — the work's writes and
the task's `FINISH` committed together; a task whose work fails is failed
into a retry after the backoff or, past its attempts, a dead letter; one
whose lease ran out while it worked is left to the worker that took it
again:

```c
/* row `row` of tasks: id, attempt, then the queue's columns; 0 finishes */
static int work(nc_conn *c, const nc_result *tasks, size_t row, void *arg) { ... }

int64_t finished = nc_queue_process(db, "jobs", 10, 0 /* the queue's lease */, work, NULL, &err);
```

Adding, taking, finishing and failing by hand are statements: `INSERT`,
`TAKE FROM jobs LIMIT n`, `FINISH TASK id OF jobs ATTEMPT n` (in the
work's transaction), `FAIL TASK id OF jobs ATTEMPT n ERROR 'why'`.

## Live queries

A query's result as the commits change it (nucleus DOCS.md §8.47): rows
of `(nc_ts, nc_diff, columns...)`, the first result each `+1`, then each
batch of changes for the caller to apply.

```c
nc_value p = nc_bool(0);
nc_result *r = nc_subscribe(db, "open_tasks", "SELECT id, title FROM tasks WHERE done = $1", &p, 1, &err);
/* ... the first result ... */
nc_result_free(r);
r = nc_changes(db, "open_tasks", 30000, &err);   /* waits up to 30 s */
/* each row: nc_ts, nc_diff (+n came, -n went), then the columns */
nc_result_free(r);
nc_unsubscribe(db, "open_tasks", &err);
```

## A cluster

Several servers named, the one wanted found among them by the role each
says it has (protocol version 12), and found again after a failover:

```c
nc_config cfg = nc_default_config();
cfg.host = "db1"; cfg.port = 20035;
cfg.hosts = "db2:20035,db3:20035";      /* tried after host, in turn */
cfg.target = "primary";                 /* or "any", "replica", "prefer-replica" */
nc_conn *db = nc_connect(&cfg, &err);
/* ... writes ... */
uint64_t token = nc_last_commit(db);    /* the newest commit seen */
cfg.target = "prefer-replica";
nc_conn *reader = nc_connect(&cfg, &err);
nc_wait_commit(reader, token, 5000, &err);   /* 1: the replica has it */
```

`nc_role(db)` says what the server is (`NC_ROLE_PRIMARY`,
`NC_ROLE_REPLICA`, `NC_ROLE_READ_ONLY`); `cfg.load_balance = 1` shuffles
the servers first (reads spread over replicas); `nc_reconnect` connects
anew.  Outside a transaction block, a statement a former primary refused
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

MIT — see [LICENSE](LICENSE).  The database itself is AGPL-3.0-only; a
program that reaches a nucleus server through this driver is not bound by
it (the repository's [COPYRIGHT](../../COPYRIGHT)).
