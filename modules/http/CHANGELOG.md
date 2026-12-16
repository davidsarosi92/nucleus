# Changelog

## Unreleased

## 0.1.0 — 2026-12-16 (preview)

- `Request::total`: how long a whole exchange may take (five minutes by
  default), so a server sending a byte within each read's timeout cannot
  hold a call; a read's timeout is an error that says so, not the OS's
  code (nucleus PLAN.md §M14.29 S2).

- A URL with spaces or control characters is refused (they would go
  into the request line); a chunk size near `usize::MAX` is refused, not
  wrapped.

- First version (nucleus PLAN.md §M14.22 E2b): `send` — `GET` or `POST`
  with headers and a body, over TLS (rustls, Mozilla's roots), plain HTTP
  only to a loopback address; the status, headers and body (length or
  chunked), a size limit and a timeout; `Error::transient` and
  `Response::retry_after` for callers that retry.  Taken from the oidc
  module, which now uses it.
