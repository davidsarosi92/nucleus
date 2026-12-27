# Changelog

## Unreleased

## 0.1.2 — 2026-12-27 (preview)

- Built against nucleus 0.5.0 (its crates' requirements raised).

## 0.1.1 — 2026-12-24 (preview)

- `on_interrupt`: a call each time the process is asked to stop, which
  may stop something smaller instead (a shell's running statement).

## 0.1.0 — 2026-12-16 (preview)

- Stop requests (issue #17): `on_stop` calls the server's shutdown on
  `SIGTERM`, `SIGINT` and `SIGHUP` (Ctrl-C, Ctrl-Break and a console
  closing on Windows); a second request ends the process at once.
