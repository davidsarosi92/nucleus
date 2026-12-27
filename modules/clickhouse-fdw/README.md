# nucleus-clickhouse-fdw

ClickHouse's tables in
[nucleus](https://github.com/davidsarosi92/nucleus) (PLAN.md §M30 A15): the
connector `clickhouse`, a client of its documented HTTP interface, with no
library of its own.

```sql
CREATE SERVER events FOREIGN DATA WRAPPER clickhouse OPTIONS (host 'ch.internal', dbname 'web');
CREATE SECRET ch_pw VALUE '…';
CREATE USER MAPPING FOR reporting SERVER events OPTIONS (user 'reader', secret 'ch_pw');
IMPORT FOREIGN SCHEMA web FROM SERVER events INTO public;
```

- **Options**: `host`, `port` (8443, not encrypted 8123), `dbname`; `tls`
  (`verify`, the default; `unverified`, `off`: an administrator's),
  `tls_ca` or `tls_pin`; `connect_timeout`; `user`, `secret`;
  `schema_name` (the database there), `table_name`, or `table 'db.name'`.
- **Answers are nucleus's**: an aggregate of no rows is NULL, a sum does
  not go round, `NaN` is above every number, an `Enum` is its text.
- **An answer is whole or an error**: rows come with an end mark of their
  own.
- **`INSERT` alone**, outside transaction blocks: ClickHouse has no
  transactions.  A value its column would store as another is refused.
- The user's profile must not say `readonly = 1` (`2` will do).

Tests against a real server: `scripts/foreign-test.sh clickhouse` (Docker);
against servers that break off: `tests/hostile.rs`.  AGPL-3.0-only.
