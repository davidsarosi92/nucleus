# nucleus-sql-fdw

What the connectors of
[nucleus](https://github.com/davidsarosi92/nucleus) to other SQL systems
share (PLAN.md §M30 A15).  A system adds a `Dialect` — its quoting, its
literals, which types it compares as nucleus does — and a `Link`, its
protocol; `Sql` is then its connector:

```rust
registry.add_connector(Arc::new(nucleus_sql_fdw::Sql::new(MyDialect, encryption)))?;
```

- **Sent only what is decided there as here**: conditions, `LIMIT` with an
  order, `GROUP BY` and aggregates, joins of two tables of one server.  The
  rest is worked out by nucleus, on the rows read.
- **One transaction there for the local one**: one snapshot for its reads,
  its own writes seen, its savepoints; committed just before the local one.
  A statement that comes while another's rows are on their way has the rest
  of them taken into memory first (256 MB at most).  A system without
  transactions (`Dialect::transactions`) is not written in a block.
- **How the link is secured**: `tls` = `verify` (the default), `unverified`
  or `off`, with `tls_ca` or `tls_pin`; the same for every system.  Less
  than `verify` to another machine is an administrator's to say.

Of them: `nucleus-mysql-fdw`, `nucleus-clickhouse-fdw`, `nucleus-trino-fdw`.
AGPL-3.0-only.
