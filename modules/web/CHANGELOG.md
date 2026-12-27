# Changelog

## Unreleased

## 0.1.6 — 2026-12-27 (preview)

- Built against nucleus 0.5.0 (its crates' requirements raised).

## 0.1.5 — 2026-12-24 (preview)

- A statement over the WebSocket `/ncp` is stopped when its client is
  gone (`Config::client_check`, gh #68).

## 0.1.4 — 2026-12-23 (preview)

- Fixed: a request's head sent a byte at a time, or blank lines before
  it, held its connection for ever (each read within the 30 s timeout);
  TLS's handshake and each head now have 30 s as a whole, or the
  connection is shut down (needs nucleus 0.4.7, nucleus-http-serve 0.1.4).

## 0.1.3 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.2 — 2026-12-19 (preview)

- Built against nucleus 0.3.0 (its crates' requirements raised).

## 0.1.1 — 2026-12-17 (preview)

- Built against nucleus 0.2.0 (its crates' requirements raised).

## 0.1.0 — 2026-12-16 (preview)

- A connection's session kept between its requests (gh #28):
  `Call::done` and `Logins::done` give a request's session back, and the
  connection's next request of the same login logs in on it again
  (`nucleus_server::session_for_reusing`, every check made again) with
  what it parsed and read of the catalog kept.  The preflight lets a page
  send `MCP-Protocol-Version` too.

- `Logins`: a login per request for a front end outside `web` (gRPC) —
  `Logins::new` (the connection's peer, TLS and defaults) and
  `session_for` (a request's `Authorization`, `?database=`, `?user=`),
  the same login not recorded twice (§M16.6b P1).
- `Reply::streamed`: a body written as it comes (server-sent events),
  without a length, the connection closed at its end (§M16.6b R2).
  `Reply` has a field `stream` and is no longer `Clone`.
- The preflight lets a page send `Accept`, `Prefer` and `Range` too, and
  every answer lets it read `Content-Range` (REST, §M16.6b R1).
- WebSockets for services (nucleus PLAN.md §M16.6b G3):
  `Service::subprotocol` and `Service::socket` — an upgrade at a
  service's path offering its subprotocol (else `400`) hands it a
  `Socket` (messages read by one thread, sent by any; `send_if`, `hold`,
  `close` with a reason) and `Logins` (sessions of a caller named in a
  message, each login checked, the first audited).
- Services beside `/ncp` (nucleus PLAN.md §M16.6b G1): `Service` (a path,
  a name, its methods, `serve`), `Web::new().with(…)`, `Call::session`
  (a session logged in as the request's caller, as at `/ncp`, its name as
  `nucleus.front_end`) and `Reply`; their preflight answered, `404` names
  them.  `Web` is no longer a unit struct: `Web::new()`.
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
