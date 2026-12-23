# nucleus-pg-compat

PostgreSQL compatibility for [nucleus](https://github.com/davidsarosi92/nucleus):
a module, so that `psql` and PostgreSQL drivers and tools can talk to a
nucleus database.  nucleus's own interface — the `ncp` protocol,
`nc_catalog` — comes first and is never shaped by this module
(nucleus PLAN.md, principle 11).

- **`Pg`** — a front end for `nucleus-server`: PostgreSQL's protocol,
  version 3 (startup with SSL accepted when the server has TLS — the
  `nucleus-tls` module — and GSS declined; trust or SCRAM-SHA-256 (over
  TLS also SCRAM-SHA-256-PLUS, bound to the session) — the
  password is proved, never sent — and the simple and extended query
  protocols, text and binary formats; results streamed as they are
  produced; `COPY … FROM STDIN`, so `psql`'s `\copy` and drivers'
  `copy_in` load data); `CancelRequest`, which stops only the statement
  that ran as it came.
- **`PgCompat`** — the SQL side, registered in a session's registry:
  `pg_catalog` (`pg_class`, `pg_attribute`, `pg_constraint`, `pg_index`,
  `pg_type`, `pg_namespace`, …) and `information_schema` as views of the
  nucleus catalog, the `pg_*` functions their queries call
  (`format_type`, `pg_get_constraintdef`, `pg_typeof`, …) and the
  `::regclass` family.  Enough for `psql`'s `\d` commands.  And
  PostgreSQL's text search: `tsvector`, `tsquery`, `to_tsvector`,
  `to_tsquery`, `plainto_` / `phraseto_` / `websearch_to_tsquery` and
  `@@`, evaluated as PostgreSQL evaluates them, the configurations
  nucleus's analyzers by name; `ts_rank`, `ts_rank_cd` and `ts_headline`
  as PostgreSQL computes them; `to_tsvector(cfg, col) @@ to_tsquery(cfg,
  'q')` is served by a text index on `col` analyzing as `cfg` (on any
  storage, partitioned tables too).  On the wire they are PostgreSQL's
  types (oids 3614, 3615), their binary forms `tsvectorsend`'s and
  `tsquerysend`'s, both ways.  The `Pg`
  front end's sessions have it (`registry()`); other sessions do not.

It is frozen: kept working, not extended for the catalog queries
particular tools send.

```rust
use std::sync::Arc;
let mut fronts = nucleus_server::FrontEnds::builtin();
fronts.add(Arc::new(nucleus_pg_compat::Pg)).unwrap();
// nucleus_server::serve_front_end(fronts.get("pg").unwrap().clone(), listener, kv, config)
```

The nucleus binary includes it: `nucleus server <dir> --pg-compat`.

## Built on the public API only

This folder is a module in nucleus's repository, built to leave it: it
depends on nucleus's public API crates (`nucleus-kv`, `nucleus-sql`'s
`ext` module, `nucleus-server`) by version, reads no files outside this
folder, and CI checks both — the boundary check and the detachability
test (`cargo package`, which builds it from its packaged form alone).

## Tests

- `tests/wire.rs` — the SQL layer's scripts (`nucleus-testkit`) and this
  module's (`tests/slt/`) over the PostgreSQL protocol, authentication,
  and the extended protocol through the `postgres` driver (text search's
  types and their binary forms too, and through nucleus's own protocol).
- `tests/catalog.rs` — this module's scripts in a local session.
- `tests/tsearch.rs` — text search against 5,407 of PostgreSQL 18's
  answers (`tests/tsearch_pg.tsv`, made by nucleus's
  `bench/text/tsearch_pg.py`: matches, queries made, ranks to the bit,
  headlines to the byte, binary forms to the byte), and the rewrite to
  the text index finding what the values do, on every kind of table.

## Licence

AGPL-3.0-only — see [LICENSE](LICENSE) and the repository's [COPYRIGHT](../../COPYRIGHT).
