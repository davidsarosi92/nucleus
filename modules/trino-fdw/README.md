# nucleus-trino-fdw

Trino's tables in
[nucleus](https://github.com/davidsarosi92/nucleus) (PLAN.md §M30 A15): the
connector `trino`, a client of its documented client protocol, with no
library of its own.

```sql
CREATE SERVER lake FOREIGN DATA WRAPPER trino OPTIONS (host 'trino.internal', dbname 'hive');
CREATE SECRET trino_pw VALUE '…';
CREATE USER MAPPING FOR reporting SERVER lake OPTIONS (user 'reader', secret 'trino_pw');
IMPORT FOREIGN SCHEMA sales FROM SERVER lake INTO public;
```

- **Options**: `host`, `port` (443, not encrypted 8080), `dbname` (the
  catalog; required); `tls` (`verify`, the default; `unverified`, `off`:
  an administrator's), `tls_ca` or `tls_pin`; `connect_timeout`; `user`,
  `secret` (a password, over an encrypted link alone); `schema_name` and
  `table_name`, or `table 'schema.name'`.
- **Written** as the catalog's connector allows, outside transaction
  blocks: each statement stays there as it is made.
  `UPDATE … SET n = n + 1` is computed there for
  `integer` and `bigint`; no `RETURNING`.
- The pages of an answer are asked of the server connected to, whatever
  host they name: the login goes nowhere else.

Tests against a real server: `scripts/foreign-test.sh trino` (Docker);
against servers that break off: `tests/hostile.rs`.  AGPL-3.0-only.
