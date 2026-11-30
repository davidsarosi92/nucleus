# Changelog

## Unreleased

- Changes as server-sent events (nucleus PLAN.md §M16.6b R2): `GET` with
  `Accept: text/event-stream` answers `snapshot`, then a `change` per
  commit (`deleted`, `inserted`), `: keep-alive` every
  `Rest::heartbeat`, `error` and the end when a run fails.
- REST (nucleus PLAN.md §M16.6b R1): a service of the `web` front end at
  `/rest` in PostgREST's forms — `select` with embeddings, filters, `or`
  / `and`, `order`, `limit`, `offset`, `Range`, one object; `POST` with
  `Prefer: return=…, resolution=…` and `on_conflict`, `PATCH`,
  `DELETE`; PostgREST's errors and statuses; an OpenAPI 3.0 document at
  `/rest/`.  Each request one statement, compiled by `nucleus-graphql`.
