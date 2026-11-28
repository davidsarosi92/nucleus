# nucleus-graphql

GraphQL for [nucleus](https://github.com/davidsarosi92/nucleus) (PLAN.md
§M16.6b, D19): a service of the `web` front end at `/graphql` whose
schema is the database's catalog, and whose every request is **one** SQL
statement, run in a session logged in as its caller — and whose
subscriptions are the database's live queries.

```sh
nucleus server ./mydb --web
curl -u nucleus:nucleus http://127.0.0.1:20039/graphql \
  -H 'Content-Type: application/json' \
  -d '{"query": "{ posts(where: {title: {_like: \"a%\"}}, order_by: {id: desc}, limit: 5) { title author { name } } }"}'
```

- **The schema from the catalog** (`nc_catalog`, as the caller sees it):
  a type per table, its columns' types (`Int`, `Float`, `String`,
  `Boolean`, and a scalar named after any other type: `bigint`,
  `numeric`, `timestamp_with_time_zone`, …), its foreign keys as
  relations both ways (`author` for `author_id`, `posts` the other way),
  comments as descriptions; introspection (`__schema`, `__type`,
  `__typename`) answered from it.
- **Hasura's names**: `posts`, `posts_by_pk(id:)`; `where:` with `_eq`,
  `_neq`, `_gt`, `_gte`, `_lt`, `_lte`, `_in`, `_nin`, `_is_null`,
  `_like`, `_ilike`, `_and`, `_or`, `_not` and a relation's own;
  `order_by`, `limit`, `offset`.
- **Mutations** (G2): `insert_<t>(objects:, on_conflict: {constraint,
  update_columns, where})`, `insert_<t>_one`, `update_<t>(where:, _set:,
  _inc:)`, `update_<t>_by_pk(pk_columns:)`, `delete_<t>(where:)`,
  `delete_<t>_by_pk`; answering `affected_rows` and `returning` (or the
  row).  Each root field one statement (`WITH m AS (INSERT … RETURNING
  *) SELECT …`), a request's in order in one transaction; a mutation by
  `GET` is `405`.
- **Subscriptions** (G3) over a WebSocket at `/graphql`
  (`graphql-transport-ws`, as Apollo's and Hasura's clients speak it):
  the login in `connection_init`'s payload (`{"headers":
  {"Authorization": "Basic …"}}`), each subscription a live query of
  the database whose result is sent whole again after each commit that
  changes it, as the caller may see it; queries and mutations work over
  the socket too.
- **One statement per request**: relations are subqueries correlated to
  their row, lists aggregated in order, the JSON written in the
  statement — no N+1.  Values are parameters and names quoted: nothing
  of the request reaches the SQL as text.
- **The database's rules**: the caller logs in as at `/ncp`
  (`Authorization: Basic` over TLS or from this machine, or `Bearer`),
  and the statement runs with their privileges, row-level security and
  statement budget.  A request's depth and number of fields are bounded
  (`Limits`).
- GraphQL over HTTP: `POST` with `application/json` (`query`,
  `variables`, `operationName`) or `application/graphql`, `GET` with
  `?query=`; any origin may call, without credentials (another media
  type is `415`, so a form of another site cannot post).

AGPL-3.0-only.
