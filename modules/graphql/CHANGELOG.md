# Changelog

## Unreleased

## 0.1.4 — 2026-12-27 (preview)

- Serves the tables of `public`: a table in another schema (§M30 A3) is
  not in the GraphQL schema.
- The row a foreign key not validated (`NOT VALID`, §M30 A4) leads to may
  be null: an older row's may be missing.
- Views of `public` (§M30 A9) are in the schema, as tables without a key.

## 0.1.3 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.2 — 2026-12-19 (preview)

- Built against nucleus 0.3.0 (its crates' requirements raised).

## 0.1.1 — 2026-12-17 (preview)

- Built against nucleus 0.2.0 (its crates' requirements raised).

## 0.1.0 — 2026-12-16 (preview)

- A request's session is given back to the connection for its next
  request of the same login (gh #28).

- `compile::compile_rows`: a query of one root field, a table's rows,
  compiled to a flat statement answering a row of JSON text per row
  (REST's changes, §M16.6b R2); `values` and `rows` are public.
- `read_schema` and `execute` are public, for front ends that build a
  `Document` of their own (`nucleus-rest`).
- Subscriptions (nucleus PLAN.md §M16.6b G3): `graphql-transport-ws` over
  a WebSocket at `/graphql` — `connection_init` with the login in its
  payload (or the upgrade's header) and a time limit, `ping` / `pong`,
  `subscribe` (a subscription a live query whose result is sent whole
  after each change; a query or mutation answered once), `complete`
  either way, `error`, the protocol's closes; each operation in a thread
  and session of its own, 64 at once.  The `Subscription` root in the
  schema; a subscription over HTTP is an error.  `Graphql` has
  `connection_init` (10 s) beside `limits`, and is no longer built as
  `Graphql { limits }` alone.
- Mutations (nucleus PLAN.md §M16.6b G2): `insert_<t>` and
  `insert_<t>_one` (defaults for what is left out, `on_conflict` by a
  unique constraint), `update_<t>` and `update_<t>_by_pk` (`_set`,
  `_inc`), `delete_<t>` and `delete_<t>_by_pk`; `affected_rows` and
  `returning` (relations too); each root field one statement, a
  request's in order in one transaction; their types in introspection
  (`Mutation`, `<t>_insert_input`, `<t>_on_conflict`, …); a table named
  as another's generated type left out; `405` for a mutation by `GET`;
  list columns take lists.
- GraphQL queries (nucleus PLAN.md §M16.6b G1): a service of the `web`
  front end at `/graphql` — a parser of executable documents, the schema
  from `nc_catalog` (tables, columns, relations both ways by foreign
  keys, comments), introspection, Hasura's filter and order forms, each
  request compiled to one SQL statement run in a session logged in as
  its caller; bounded depth and fields.
