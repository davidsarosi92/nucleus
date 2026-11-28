# Changelog

## Unreleased

- The front end `web` (nucleus PLAN.md §M16.6b W1): the nucleus protocol
  over WebSocket at `GET /ncp` (RFC 6455, subprotocol `ncp`), into the
  server TCP clients reach — login, roles, budgets, live queries — with
  the client's address and TLS; `426` for `/ncp` without the upgrade,
  `404` elsewhere.
