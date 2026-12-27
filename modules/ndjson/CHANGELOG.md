# Changelog

## Unreleased

## 0.1.5 — 2026-12-27 (preview)

- Built against nucleus 0.5.0 (its crates' requirements raised).

## 0.1.4 — 2026-12-24 (preview)

- A session ended from another one (`nc_end_session`) has its connection
  closed (gh #69; needs nucleus 0.4.8).

## 0.1.3 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.2 — 2026-12-19 (preview)

- Built against nucleus 0.3.0 (its crates' requirements raised).

## 0.1.1 — 2026-12-17 (preview)

- Built against nucleus 0.2.0 (its crates' requirements raised).

## 0.1.0 — 2026-12-16 (preview)

- First version (nucleus PLAN.md §M16.5 S6): the `Ndjson` front end —
  newline-delimited JSON over TCP onto streams: a login, `append`
  (entries converted to the stream's column types), `subscribe` (entries
  from a `seq` on, live, with heartbeats; a gap named with where the
  stream begins), errors as JSON with their SQLSTATE.
