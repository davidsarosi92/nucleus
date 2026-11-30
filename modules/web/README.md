# nucleus-web

[nucleus](https://github.com/davidsarosi92/nucleus) where TCP cannot go
(PLAN.md §M16.6b, D19): the nucleus protocol carried over WebSocket and
over HTTP, for browsers and the serverless and edge runtimes that cannot
open a TCP connection.

```sh
nucleus server ./mydb --web       # ws://127.0.0.1:20039/ncp, http://127.0.0.1:20039/ncp
```

```ts
import { connect } from "nucleus-db";
const db = await connect("ws://nucleus:nucleus@127.0.0.1:20039/ncp");     // a session
const one = await connect("https://nucleus:pw@db.example.com:20039/ncp"); // a request at a time
```

- **A front end** (`nucleus_server::FrontEnd`, named `web`, default
  `127.0.0.1:20039`).
- **Over WebSocket** (W1): `GET /ncp` with `Upgrade: websocket` (RFC
  6455; the subprotocol `ncp` named when offered) opens a WebSocket whose
  binary messages carry the protocol's bytes both ways — the same server
  as TCP's: Hello, the SCRAM login (no channel binding: a page cannot see
  the certificate), tokens, roles, budgets, transactions, streams and
  live queries, with the client's address (the throttle, the audit) and
  the TLS it came over (`wss://`).
- **Over HTTP** (W2): `POST /ncp?version=<v>&database=<db>`
  (`Content-Type: application/vnd.nucleus.ncp`) runs the messages in its
  body in a session of its own, logged in by the request's
  `Authorization` — `Basic` (over TLS or from this machine only) or
  `Bearer` — and answers with the server's messages.  A refused login is
  `401` (`28P01: …`), throttled and audited as over TCP; a connection's
  requests with the same proof are one login in the audit log.  No
  transaction spans two requests; no live query.
- **Services beside `/ncp`** (`Service`, `Web::new().with(…)`): a module
  answers requests at a path of its own — GraphQL at `/graphql`
  (`nucleus-graphql`) — each in a session logged in as its caller by the
  same `Authorization` (`Call::session`); an answer may be streamed
  (`Reply::streamed`: server-sent events, REST's changes).
- **Any origin may call**: the caller is named inside the protocol or in
  each request, never by a cookie (`Access-Control-Allow-Origin: *`,
  without credentials; the preflight answered).  A `POST` must say
  `ncp`'s media type, so a form of another site cannot post to it.
- Measured on one machine — over WebSocket beside TCP: a point query 29
  µs either way, 100,000 rows 18.6 ms against 18.2 ms; over HTTP: a
  request's cost in the server 44 µs, from Node's `fetch` a point query
  113 µs against 38 µs over TCP.

AGPL-3.0-only.
