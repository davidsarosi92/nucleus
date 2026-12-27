# nucleus-odbc-fdw

The tables of whatever has an ODBC driver (Oracle, DB2, others) in
[nucleus](https://github.com/davidsarosi92/nucleus), through a bridge
(PLAN.md §M30 A15): the connector `odbc`, a client of the program
`nucleus-odbc`, which loads the drivers.  No foreign code here.

```sql
CREATE SERVER erp FOREIGN DATA WRAPPER odbc OPTIONS (host '127.0.0.1', dbname 'erp');
CREATE USER MAPPING FOR reporting SERVER erp OPTIONS (user 'READER', secret 'erp_pw');
IMPORT FOREIGN SCHEMA "SALES" FROM SERVER erp INTO public;
```

- **Options**: `host`, `port` (20050) of the bridge, `dbname` (the
  bridge's name for the source); `tls`, `tls_ca`, `tls_pin`: the link to
  the bridge; `connect_timeout`; `user`, `secret`: the source's own login;
  `schema_name`, `table_name`, or `table 'schema.name'`.
- **Sent**: conditions on numbers, dates and time stamps, their order,
  `count`, `min`, `max`, `GROUP BY`, joins on them.  An equality of texts
  is sent to skip rows by and tested again here: nobody here knows the
  source's collation.
- **Constants** are bound as parameters, never written into the statement.
- **Writes** go a row at a time, in one transaction there for the local
  one, where the source has transactions.

`wire` is what the two say to each other.  AGPL-3.0-only.
