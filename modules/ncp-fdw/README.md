# nucleus-ncp-fdw

Federation with another nucleus for
[nucleus](https://github.com/davidsarosi92/nucleus) (PLAN.md §M24 X7): the
`nucleus` connector reads a table of a nucleus server as a foreign table,
over the nucleus protocol (`ncp`) through nucleus's own Rust driver,
`nucleus-client`.

```rust
use std::sync::Arc;
use nucleus_sql::ext::Registry;

let mut r = Registry::builtin();
// TLS from the tls module, the certificate checked as the options say.
r.add_connector(Arc::new(nucleus_ncp_fdw::Nucleus::new(Some(Box::new(|check| {
    use nucleus_ncp_fdw::Check;
    use nucleus_tls::ClientTls;
    let tls = match check {
        Check::Public => ClientTls::new(),
        Check::Authority(pem) => ClientTls::with_ca_pem(pem.as_bytes())?,
        Check::Pinned(sha256) => ClientTls::pinned(*sha256),
    };
    Ok(Arc::new(tls.latest_only()?)) // TLS 1.3
})))))?;
```

```sql
CREATE SERVER hq FOREIGN DATA WRAPPER nucleus
    OPTIONS (host 'hq.internal', port '20035', dbname 'sales');
CREATE SECRET hq_pw VALUE '…';
CREATE USER MAPPING FOR reporting SERVER hq OPTIONS (user 'reader', secret 'hq_pw');
IMPORT FOREIGN SCHEMA public FROM SERVER hq INTO public;
CREATE FOREIGN TABLE big_orders SERVER hq OPTIONS (table_name 'orders');
```

- **Options** (a server's, a mapping's and a table's together; any other
  is refused, `22023`): `host`, `port` (20035), `dbname` (`nucleus`),
  `tls` (`on`; `off` to this machine's loopback alone), `tls_ca` (the
  certificate's authority, PEM) or `tls_pin` (the certificate's SHA-256),
  for one no public authority issued,
  `connect_timeout` (seconds, 10), `fetch_size` (rows a batch, 10000);
  `user` (`nucleus`) and `secret` (its password); `schema_name` and
  `table_name`, or `table 'name'`.
- **Encrypted, or not sent.**  TLS 1.3 alone; the certificate checked; the
  login bound to the connection (`tls-exporter`, RFC 9266), the password
  never sent.  A server that does not do so is refused (`08001`).  Where
  the server is and how it is checked is `CREATE SERVER`'s to say, not a
  mapping's or a table's (`42501`).
- **Everything sent.**  The remote engine is nucleus, so it decides every
  condition as this one does: each conjunct (`=`, `<>`, ranges, `IN`,
  `IS [NOT] NULL`, `[I]LIKE`) is bid exact and sent as SQL over the remote
  columns, its constants bound as parameters (`$1`, `$2`, … in the
  protocol's binary form — no literal is written), and a `LIMIT` with
  them.  A remote column of another type than the foreign table's is cast
  to it there (`CAST(k AS text) < $1`), so it compares as here; an enum by
  its label.  Kept here: an enum's ranges and patterns, a `record`'s
  comparisons, an `IN` list of more than 10000 values.
- **Read only.**  `INSERT`, `UPDATE` and `DELETE` are refused (`0A000`).
- **One snapshot a read.**  Each read is one remote `REPEATABLE READ READ
  ONLY` transaction (snapshot isolation); its rows come in columnar
  batches (`Client::batches`), the server waiting for each to be read.  A
  thread of the read's own holds the connection and reads the next batch
  while this one is used; dropping the read stops the remote statement.
- **Values** cross as themselves, every type nucleus has: booleans, the
  integers, `real`, `double precision`, `numeric`, text, `char(n)`,
  `bytea`, dates and times, intervals, `inet`, `cidr`, arrays, enums (as
  their labels), and the registered types (`uuid`, `json`, `vector`,
  `sparsevec`, …) by their canonical bytes, checked as the server checks
  a parameter's.  A `record` parameter, or a registered type this process
  does not have, is refused (`0A000`).
- **Columns** by the remote catalog (`nc_catalog.columns`: types and
  nullability); anything else (`nc_catalog.tables`, say) by a statement's
  result columns.
  `IMPORT FOREIGN SCHEMA public` imports every table; an enum column is
  imported as text.  Any other schema of a server of 0.5.0 on, too.
- **Errors** keep the remote SQLSTATE (both ends are nucleus); a failed
  connection is `08006`.
- **Every wait bounded** by the statement's time left
  (`statement_timeout`; 300 s without one): connecting, the login, each
  batch.
- **What may be reached.**  The server's address is
  `nucleus://host:port/dbname` to the database's `external_urls`; a role
  other than an administrator reaches a private, loopback or link-local
  address only when it is listed.

## Tests

`cargo test -p nucleus-ncp-fdw` runs the unit tests (values both ways,
the SQL a conjunct is sent as, options) and a real nucleus server
started in the test process on a free port: `IMPORT FOREIGN SCHEMA`,
counts over many batches, every type round-tripping, conditions and
limits sent, a column declared as another type, a join with a local
table, a wrong password's SQLSTATE, the address check, and a silent
server given up.

Licence: AGPL-3.0-only (see `LICENSE` and the repository's `COPYRIGHT`).
