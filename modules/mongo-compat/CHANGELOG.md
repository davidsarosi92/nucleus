# Changelog

## Unreleased

## 0.1.6 — 2026-12-27 (preview)

- Collections are those of schema `public`, whatever schemas there are
  (§M30 A3).

## 0.1.5 — 2026-12-24 (preview)

- A command is stopped when its client is gone (`Config::client_check`,
  gh #68).

## 0.1.4 — 2026-12-23 (preview)

- Fixed: a connection that never logged in and said nothing, or a byte
  at a time, held its thread for ever; one whose next message has not
  come within the server's `login_timeout` (60 s, `--login-timeout`)
  before it logs in is now shut down — a driver's monitoring connection,
  a `hello` every 10 s, is kept (needs nucleus 0.4.7).

## 0.1.3 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.2 — 2026-12-19 (preview)

- Built against nucleus 0.3.0 (its crates' requirements raised).

## 0.1.1 — 2026-12-17 (preview)

- Built against nucleus 0.2.0 (its crates' requirements raised).

## 0.1.0 — 2026-12-16 (preview)

- First version (nucleus PLAN.md §M16 Q5): the `Mongo` front end —
  `OP_MSG` and the first `OP_QUERY` `hello`, SCRAM-SHA-256, CRUD and
  queries through nucleus's document compiler, BSON as Extended JSON.
