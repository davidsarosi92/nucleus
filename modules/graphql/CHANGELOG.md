# Changelog

## Unreleased

- GraphQL queries (nucleus PLAN.md §M16.6b G1): a service of the `web`
  front end at `/graphql` — a parser of executable documents, the schema
  from `nc_catalog` (tables, columns, relations both ways by foreign
  keys, comments), introspection, Hasura's filter and order forms, each
  request compiled to one SQL statement run in a session logged in as
  its caller; bounded depth and fields.
