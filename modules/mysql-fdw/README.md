# nucleus-mysql-fdw

MySQL's and MariaDB's tables in
[nucleus](https://github.com/davidsarosi92/nucleus) (PLAN.md §M30 A15): the
connector `mysql`, a client of their documented protocol, with no library
of theirs.

```sql
CREATE SERVER shop FOREIGN DATA WRAPPER mysql OPTIONS (host 'db.internal', dbname 'shop');
CREATE SECRET shop_pw VALUE '…';
CREATE USER MAPPING FOR reporting SERVER shop OPTIONS (user 'reader', secret 'shop_pw');
IMPORT FOREIGN SCHEMA shop FROM SERVER shop INTO public;
```

- **Options**: `host`, `port` (3306), `dbname`; `tls` (`verify`, the
  default; `unverified`, `off`: an administrator's), `tls_ca` or `tls_pin`;
  `connect_timeout` (seconds, 10); `user`, `secret`; `schema_name` (the
  database there), `table_name`, or `table 'database.name'`.
- **Logins**: `caching_sha2_password`, `sha256_password`,
  `mysql_native_password`; `mysql_clear_password` over a checked link
  alone.  Not MariaDB's `ed25519` and `parsec`.
- **Text is compared as nucleus compares it**, by its bytes, whatever the
  column's collation: `'a'` is not `'A'`, nor `'a '`.  An equality still
  finds its row by an index there.  Texts are sorted here.
- **Writes**: `INSERT`, `UPDATE`, `DELETE`, in one transaction there for the
  local one.  A table of an engine without transactions (MyISAM) undoes
  nothing.
  `UPDATE … SET n = n + 1` is computed there, each column from
  the row as it was; no `RETURNING`.

Tests against real servers: `scripts/foreign-test.sh mysql` (Docker).
AGPL-3.0-only.
