# Changelog

## Unreleased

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
