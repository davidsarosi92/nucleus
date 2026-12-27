# nucleus-sqlserver-fdw

SQL Server's tables in
[nucleus](https://github.com/davidsarosi92/nucleus) (PLAN.md §M30 A15): the
connector `sqlserver`, a client of its documented protocol (TDS), with no
library of Microsoft's.

```sql
CREATE SERVER erp FOREIGN DATA WRAPPER sqlserver OPTIONS (host 'sql.internal', dbname 'erp');
CREATE SECRET erp_pw VALUE '…';
CREATE USER MAPPING FOR reporting SERVER erp OPTIONS (user 'reader', secret 'erp_pw');
IMPORT FOREIGN SCHEMA dbo FROM SERVER erp INTO public;
```

- **SQL Server 2019 or later**: texts are read and compared in UTF-8.
- **Options**: `host`, `port` (1433), `dbname`; `tls` (`verify`, the
  default; `unverified`: an administrator's; `off`: to this machine alone,
  the login shows the password), `tls_ca` or `tls_pin`; `connect_timeout`
  (seconds, 10); `user`, `secret`; `schema_name`, `table_name`, or
  `table 'schema.name'`.
- **Logins**: SQL Server's own.  Not Windows's (Kerberos, NTLM), nor
  Entra's.
- **Encryption**: TLS from the first byte (TDS 8.0) where the server has
  it, else as TDS 7.4 begins it, before the login.
- **Text is compared as nucleus compares it**, by its bytes, whatever the
  column's collation.  An equality still finds its row by an index there.
- **Writes**: `INSERT`, `UPDATE`, `DELETE`, in one transaction there for the
  local one.  A character a `varchar`'s code page lacks is refused, where
  SQL Server would store `?`.
  `UPDATE … SET n = n + 1` is computed there, but a
  `numeric` times a value, which it may round; no `RETURNING`.
- **A transaction's reads** are of one snapshot where the database has
  `ALLOW_SNAPSHOT_ISOLATION ON`; else each statement sees what is
  committed by then.

Tests against a real server: `ACCEPT_EULA=Y scripts/foreign-test.sh
sqlserver` (Docker; for who accepts Microsoft's terms for its image).
AGPL-3.0-only.
