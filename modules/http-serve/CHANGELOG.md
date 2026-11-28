# Changelog

## Unreleased

- `Request::param` and `decode`: a query string's parameters, `%xx` and
  `+` decoded (nucleus PLAN.md §M16.6b W2).
- HTTP/1.1 requests read (`read_request`, `Limits`, `Request`), moved
  from the web console; WebSocket (RFC 6455): `is_upgrade`, `accept`,
  `connect`, and `WebSocket` — whole messages, or a byte stream of
  binary ones; pings answered, closes echoed, masks checked, messages
  bounded (64 MiB).  nucleus PLAN.md §M16.6b W1.
