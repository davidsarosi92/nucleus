# nucleus-rest

REST for [nucleus](https://github.com/davidsarosi92/nucleus) (PLAN.md
§M16.6b, D19): a service of the `web` front end at `/rest` whose
resources are the database's tables, asked in PostgREST's forms, each
request **one** SQL statement run in a session logged in as its caller.

```sh
nucleus server ./mydb --web
curl -u nucleus:nucleus \
  'http://127.0.0.1:20039/rest/posts?select=title,author(name)&title=like.a*&order=id.desc&limit=5'
curl -u nucleus:nucleus http://127.0.0.1:20039/rest/posts \
  -H 'Content-Type: application/json' -H 'Prefer: return=representation' \
  -d '{"id": 7, "title": "hello"}'
```

- **Reads** — `GET /rest/<table>`: `select` (columns, `*`,
  `alias:column`, embeddings by foreign keys both ways, by the relation's
  name or the table it leads to, nested); filters `col=eq.v` and `neq`,
  `gt`, `gte`, `lt`, `lte`, `like` and `ilike` (`*` for `%`), `in.(…)`,
  `is.null|true|false`, `not.` before any, `or=(…)` and `and=(…)`
  nested; `order=col.desc.nullslast,…` (also through a to-one
  embedding: `author(name).asc`); `limit`, `offset`, `Range: 0-24`;
  each of them on a to-many embedding too (`posts.order=id.desc`,
  `posts.limit=3`).  `Content-Range` says the rows answered;
  `Accept: application/vnd.pgrst.object+json` asks for one object
  (`406` otherwise).
- **Writes** — `POST` an object or a list (a column left out takes its
  default), `Prefer: resolution=merge-duplicates | ignore-duplicates`
  with `on_conflict=<columns>` (the primary key by default); `PATCH` and
  `DELETE` the rows the filters pick.  `Prefer: return=representation`
  answers the rows as `select` asks, else nothing (`201`, `204`).
- **One statement per request**: the request is read into
  `nucleus-graphql`'s tree and compiled by its compiler — embeddings are
  subqueries correlated to their row, the JSON is built in the
  statement, values are parameters (`CAST($n AS type)`: PostgREST's text
  values read by the column's type) and names are checked and quoted.
- **The database's rules**: the caller logs in as at `/ncp`
  (`Authorization: Basic` over TLS or from this machine, or `Bearer`);
  privileges, row-level security and the statement budget are the
  database's.  Errors are PostgREST's (`code`, `message`, `details`,
  `hint`), with its statuses for the SQLSTATE (`42501` `403`, `23505`
  `409`, `42P01` `404`, …).
- **Changes** — `GET` with `Accept: text/event-stream`: server-sent
  events, `snapshot` (the rows) then a `change` per commit
  (`{"deleted": […], "inserted": […]}`, `id` the commit), a
  `: keep-alive` while nothing changes — the `GET`'s query kept as a
  live query in the caller's session, by key when it reads one table.
  ```sh
  curl -N -u nucleus:nucleus -H 'Accept: text/event-stream' \
    'http://127.0.0.1:20039/rest/posts?select=id,title&draft=is.false'
  ```
- **`GET /rest/`**: an OpenAPI 3.0 document of the tables the caller
  sees — a path per table, its methods and parameters, a schema per
  table from its columns.

Not taken here: casts and JSON paths in `select`, embedding hints
(`!inner`, `!fk`), many-to-many embedding through a join table, filters
on a to-one embedding, `Prefer: count=exact`, CSV, RPC.

AGPL-3.0-only.
