# Changelog

## Unreleased

- The nucleus protocol over HTTP, a request at a time (nucleus PLAN.md
  §M16.6b W2): `POST /ncp?version=…&database=…` (`application/vnd.nucleus.ncp`)
  runs its messages in a session of its own (`Exchange::logged_in`),
  logged in by `Authorization: Basic` (over TLS or from this machine) or
  `Bearer`; `401` with `WWW-Authenticate` for a refused login, throttled
  and audited, a connection's repeated logins recorded once; the
  preflight answered, any origin without credentials; connections kept
  alive.
- The front end `web` (nucleus PLAN.md §M16.6b W1): the nucleus protocol
  over WebSocket at `GET /ncp` (RFC 6455, subprotocol `ncp`), into the
  server TCP clients reach — login, roles, budgets, live queries — with
  the client's address and TLS; `426` for `/ncp` without the upgrade,
  `404` elsewhere.
