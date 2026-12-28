# Changelog

## Unreleased

## 0.1.1 — 2026-12-28 (preview)

- `Connector::writes`: its servers may be attached to be written
  (`ATTACH SERVER … OPTIONS (writable 'true')`, nucleus 0.5.1).

## 0.1.0 — 2026-12-27 (preview)

- `UPDATE … SET n = n + 1` (`Dialect::computes`, `sets_in_turn`), and a
  schema that is not there is said so (`Dialect::schema_query`).
- The first version: `Dialect`, `Link`, `Sql`, the option `tls` (PLAN.md §M30
  A15).
