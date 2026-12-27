# nucleus-pg-fdw

Federation with PostgreSQL for [nucleus](https://github.com/davidsarosi92/nucleus)
(PLAN.md §M24): a client of PostgreSQL's frontend/backend protocol v3,
written from PostgreSQL's protocol documentation, and the reading of the
text it returns as nucleus's values.

```rust
use nucleus_pg_fdw::client::{Client, Config, Isolation};
use nucleus_pg_fdw::convert::RowConverter;

let mut pg = Client::connect(&Config {
    host: "db.example".into(),
    user: "reader".into(),
    password: Some("…".into()),
    database: "shop".into(),
    ..Config::default()
})?;
pg.begin(Isolation::RepeatableRead, true)?;
let snapshot = pg.export_snapshot()?;      // other readers: begin_with_snapshot
let mut rows = pg.query_iter("SELECT id, total FROM public.orders WHERE total > $1",
                             &[Some("100")], 10_000)?;
let conv = RowConverter::new(rows.columns());
while let Some(batch) = rows.next_batch()? {
    for row in batch {
        let values = conv.convert(row)?;   // Vec<nucleus_sql::ext::Value>
    }
}
```

- **A pinned session.**  Every connection starts with `TimeZone=UTC`,
  `DateStyle=ISO`, `IntervalStyle=postgres`, `extra_float_digits=3`,
  `search_path=pg_catalog`, `client_encoding=UTF8`, `bytea_output=hex`
  and `standard_conforming_strings=on` (`client::PINNED`), checked against
  what the server reports and set again where a pooler dropped them, so
  the text the server sends means one thing.  `Config::settings` adds or
  overrides run-time parameters.
- **Logins**: trust, cleartext password, MD5, SCRAM-SHA-256 (nucleus's
  own SCRAM client, `nucleus-crypto`; SCRAM-SHA-256-PLUS, bound to the TLS
  channel, when the server offers it).  A server that ends SCRAM without
  proving it knows the password is refused.
- **TLS** through the `nucleus_client::Tls` trait, which `nucleus-tls`'s
  `ClientTls` implements — this crate carries no TLS library.
  `sslmode`: `Disable`, `Prefer` (the default), `Require`, `VerifyFull`;
  what is checked is the `Tls`'s choice (`ClientTls::without_verification`
  for libpq's `require`, `ClientTls::with_ca_pem` / `new` for
  `verify-full`).  A foreign server's `sslmode` is `verify-full` unless it
  is on this machine; less is an administrator's to write; `tls_ca` (PEM)
  or `tls_pin` (a certificate's SHA-256) for a certificate no public
  authority issued.
- **Queries**: `simple_query` (several statements, a result each),
  `query` / `query_typed` (the extended protocol, text parameters),
  `describe` (parameter and result types without running), `query_iter`
  (a portal fetched `fetch_size` rows at a time — `Execute` with a row
  limit and `Flush`, so it works outside a transaction block too), and
  `copy_out` / `copy_out_rows` (`COPY … TO STDOUT` in text format,
  streamed to a callback — the bulk read; a failing callback cancels the
  `COPY`).  Rows are `Vec<Option<String>>` with the `RowDescription`
  (names, type OIDs, type modifiers).
- **Errors** carry the server's fields (severity, SQLSTATE, message,
  detail, hint, position, schema, table, column, constraint); notices go
  to a handler if one is set.  `From<client::Error>` for
  `nucleus_sql::ext::Error` keeps the common SQLSTATEs (else `HV000`).
- **Transactions**: `begin(isolation, read_only)`, `commit` (an error if
  the transaction had failed), `rollback`, savepoints, and
  `export_snapshot` / `set_snapshot` / `begin_with_snapshot` for parallel
  readers of one state.
- **Cancellation**: `cancel_token()` gives a `CancelToken` (`Clone`,
  `Send`) whose `cancel()` sends a `CancelRequest` on a connection of its
  own (over TLS if the session used it).
- **Every wait bounded**: the name lookup, connecting, TLS and the login
  by `connect_timeout`; each read by `read_timeout` (a read that runs out
  cancels the statement on the server and retires the connection); each
  write by `write_timeout`.
- **Values** (`convert`): by type OID — `bool`, `int2/4/8`, `oid`,
  `float4/8`, `numeric`, `text`, `varchar`, `bpchar`, `name`, `bytea`,
  `date`, `time`, `timestamp`, `timestamptz`, `interval`, `inet`, `cidr`,
  `uuid`, `json`, `jsonb` and one-dimensional arrays of the scalar ones —
  read by nucleus-sql's own input functions (`Value::from_text`); other
  types as text.  A value nucleus cannot
  hold (`'infinity'::date`, `'NaN'::numeric`, a multidimensional array)
  is an error, not a wrong value.
- **Quoting** (`quote`): `quote_ident`, `quote_qualified`,
  `quote_literal`, `quote_nullable`.

## As foreign tables

The connector `postgres` (`Postgres`) reads and writes PostgreSQL's tables
from SQL, every read and write of a local transaction in one there:

```sql
CREATE SERVER sales FOREIGN DATA WRAPPER postgres OPTIONS (host 'db.internal', dbname 'sales');
CREATE USER MAPPING FOR reporting SERVER sales OPTIONS (user 'reader', secret 'sales_pw');
IMPORT FOREIGN SCHEMA public FROM SERVER sales INTO public;
UPDATE stock SET n = n - 1 WHERE id = 7 RETURNING n;
```

`UPDATE` sets constants, another column, or a column plus, minus or times
a constant, computed there; `RETURNING` works on all three writes; `ON
CONFLICT` does not (`0A000`).

## Tests

`cargo test -p nucleus-pg-fdw` runs the unit tests (messages encoded and
decoded from canned bytes, SCRAM against nucleus's own server side) and,
where PostgreSQL's binaries are found (`NUCLEUS_PG_BIN`, Homebrew's
`postgresql@N`, Debian's `/usr/lib/postgresql/N/bin`), a throwaway
cluster: `initdb` in a temporary directory, started on a free port with
TLS and users for each login method, every test against it, then stopped
and removed.  Without the binaries the test says so and passes;
`NUCLEUS_PG_TEST=0` skips it, `NUCLEUS_PG_TEST=1` fails without them.

Licence: AGPL-3.0-only (see `LICENSE` and the repository's `COPYRIGHT`).
