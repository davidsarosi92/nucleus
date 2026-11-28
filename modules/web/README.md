# nucleus-web

[nucleus](https://github.com/davidsarosi92/nucleus) where TCP cannot go
(PLAN.md §M16.6b, D19): the nucleus protocol carried over WebSocket, for
browsers and the serverless and edge runtimes that cannot open a TCP
connection.

```sh
nucleus server ./mydb --web                  # ws://127.0.0.1:20039/ncp
```

```ts
import { connect } from "nucleus-db";
const db = await connect("ws://nucleus:nucleus@127.0.0.1:20039/ncp");
```

- **A front end** (`nucleus_server::FrontEnd`, named `web`, default
  `127.0.0.1:20039`): `GET /ncp` with `Upgrade: websocket` (RFC 6455;
  the subprotocol `ncp` named when offered) opens a WebSocket whose
  binary messages carry the protocol's bytes both ways.
- **The same server as TCP's**: Hello, the SCRAM login (no channel
  binding: a page cannot see the certificate), tokens, roles, budgets,
  transactions, streams and live queries — with the client's address
  (the throttle, the audit) and the TLS it came over (`wss://`, the
  server's certificate).
- **No origin check is needed**: the login is inside the protocol, never
  a cookie, so a page of another origin gains nothing it could not do
  with the password itself.
- Measured beside TCP on one machine: a point query 29 µs either way,
  100,000 rows 18.6 ms against 18.2 ms, a login 12 ms either way.

AGPL-3.0-only.
