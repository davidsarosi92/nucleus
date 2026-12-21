# Changelog

## Unreleased

## 0.1.3 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.2 — 2026-12-19 (preview)

- Built against nucleus 0.3.0 (its crates' requirements raised).

## 0.1.1 — 2026-12-17 (preview)

- Built against nucleus 0.2.0 (its crates' requirements raised).

## 0.1.0 — 2026-12-16 (preview)

- Its HTTP request reader is `nucleus-http-serve`'s, shared with the other
  front-end modules.
- The page takes a backend (`nucleusConsole.start(backend, {title, tour})`)
  and a guided tour, so the playground (PLAN.md §M14.17 E4) runs it on
  the engine in WebAssembly; `ANALYZE QUERY`'s findings are shown as
  findings wherever they come back, not only from Lint.
- The web console: the front end `console` (HTTP, TLS with the server's
  certificate), the server's login, sessions under a cookie, the JSON API,
  the page — tables, SQL, plans drawn, the linter's findings, a history.
