# Changelog

## Unreleased

## 0.1.5 — 2026-12-27 (preview)

- Built against nucleus 0.5.0 (its crates' requirements raised).

## 0.1.4 — 2026-12-23 (preview)

- `read_request_then`: `read_request`, calling a function once the head
  is read, before the body — for a server to bound the head's time as a
  whole and the body's by each read.

## 0.1.3 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.2 — 2026-12-19 (preview)

- Built against nucleus 0.3.0 (its crates' requirements raised).

## 0.1.1 — 2026-12-17 (preview)

- Built against nucleus 0.2.0 (its crates' requirements raised).

## 0.1.0 — 2026-12-16 (preview)

- `h2`: a stream answered is let go before its last frame is written, so
  a client that opens its next stream the moment it reads the end is not
  refused (`REFUSED_STREAM`) at the stream limit.
- `hpack`: an integer is summed in 64 bits; one past `usize` (on a
  32-bit target) is refused as too large instead of overflowing.
- `h2`: a request reaches its handler at its headers, its body a `Body`
  read as it comes (`part`) or whole (`whole`) — bidirectional streams;
  the stream's window given back as the handler reads.  `Handler` takes
  `(Request, Body, Response)` (nucleus PLAN.md §M16.6b P2).
- HTTP/2 for a server (`h2`, RFC 9113) and HPACK (`hpack`, RFC 7541),
  synchronous: a connection's requests on its threads, flow control both
  ways, an answer's frames held and written together (`Response::hold`),
  windows given back in steps (nucleus PLAN.md §M16.6b P1).
- A WebSocket read that times out (or would block) leaves the stream as
  it was: the frame and the message begun are read on by the next call
  (`websocket::timed_out`); `WebSocket::close_because` (a close with its
  reason) and `close_received` (the other side's code and reason)
  (nucleus PLAN.md §M16.6b G3).
- `Request::param` and `decode`: a query string's parameters, `%xx` and
  `+` decoded (nucleus PLAN.md §M16.6b W2).
- HTTP/1.1 requests read (`read_request`, `Limits`, `Request`), moved
  from the web console; WebSocket (RFC 6455): `is_upgrade`, `accept`,
  `connect`, and `WebSocket` — whole messages, or a byte stream of
  binary ones; pings answered, closes echoed, masks checked, messages
  bounded (64 MiB).  nucleus PLAN.md §M16.6b W1.
