# Changelog

## Unreleased

## 0.1.0 — 2026-12-22 (preview)

- The Rust client's TLS (`ClientTls`), moved out of `nucleus-tls` into a
  crate of its own under MIT, as the client is: a program reaching a
  server over TLS no longer builds the server's crates (AGPL-3.0-only).
