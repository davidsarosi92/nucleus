# nucleus-http-serve

HTTP/1.1 requests read, and WebSocket spoken, for the front-end modules
of [nucleus](https://github.com/davidsarosi92/nucleus) — the web console,
`ncp` over WebSocket (`nucleus-web`), GraphQL, REST and gRPC (PLAN.md
§M16.6b).  The standard library only (SHA-1 and base64 from
`nucleus-crypto`).

- `read_request(reader, Limits)`: one request — its head (16 KiB by
  default) and a body by `Content-Length` (1 MiB by default; chunked
  bodies refused); malformed ones are `InvalidData`.  `Request`: `path`,
  `query`, `header`, `header_has`, `cookie`, `keep_alive`.
- `websocket`: `is_upgrade(&request)`, `accept(&request, writer,
  protocol)` (the `101`), `connect(stream, host, path, protocol)` (a
  client's handshake), and `WebSocket::server` / `WebSocket::client`:
  `read_message`, `send`, `close` — or `Read` and `Write` as a byte
  stream of binary messages.  A server requires masked frames, a client
  masks; pings are answered, a close echoed; reserved bits, control
  frames too long or fragmented, text that is not UTF-8 and messages
  past 64 MiB close the connection with RFC 6455's codes.
- `hpack` (RFC 7541): `Decoder` (the static and dynamic tables, size
  updates, Huffman strings, a header list's limit) and `encode`
  (literals never indexed, so stateless).
- `h2` (RFC 9113): `serve(stream, control, Limits, handler)` — a server
  connection, synchronous: the preface, `SETTINGS`, `HEADERS` and
  `CONTINUATION`, `DATA`, `PING`, `RST_STREAM`, `GOAWAY`, padding;
  flow control both ways; each request handed at its headers
  (`Request`) to one of the connection's threads with its `Body` (read
  as it comes, `part`, or `whole`) and its `Response` — `headers`,
  `data` (split to the peer's frame size, waiting for its windows),
  `hold` and `flush` (frames written together), `cancelled`.  No server
  push; priorities ignored.

AGPL-3.0-only.
