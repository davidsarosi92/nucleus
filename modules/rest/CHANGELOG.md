# Changelog

## Unreleased

## 0.1.4 — 2026-12-27 (preview)

- Serves the tables of `public`: a table in another schema (§M30 A3) has
  no path.
- Views of `public` (§M30 A9) are served.

## 0.1.3 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.2 — 2026-12-19 (preview)

- Built against nucleus 0.3.0 (its crates' requirements raised).

## 0.1.1 — 2026-12-17 (preview)

- Built against nucleus 0.2.0 (its crates' requirements raised).

## 0.1.0 — 2026-12-16 (preview)

- A read's or a write's session is given back to the connection for its
  next request of the same login (gh #28).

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
