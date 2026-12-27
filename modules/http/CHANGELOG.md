# Changelog

## Unreleased

## 0.1.3 — 2026-12-27 (preview)

- `Kept`: requests on a connection the caller made, one after another
  (`Stream::again`) — for the connectors of other systems (§M30 A15).
- Post-quantum key agreement (X25519MLKEM768) with whoever has it, X25519
  and P-256 with the others; the cryptography is AWS-LC's (aws-lc-rs) in
  place of ring's, whose C needs a C compiler for the target (§M30 A13).

## 0.1.2 — 2026-12-22 (preview)

- On rustls 0.23.49 (it was 0.23.46; 0.23.47 fixed a TLS 1.3 server's
  early data check, GHSA-2mjx-qc3c-rqvc — no nucleus server takes early
  data).  Still ring's cryptography: rustls deprecates ring's provider
  for lacking post-quantum key exchange, a choice left open (PLAN.md
  §M14.25).

## 0.1.1 — 2026-12-17 (preview)

- For file sources (nucleus PLAN.md §M24): `head` (`Meta`:
  `content_length`, `etag`, `last_modified`, `accepts_ranges`);
  `get_range` with a `Range` (`bytes=a-b`, `a-`, `-n`, RFC 9110 §14) and
  `If-Match` — a `206` checked against its `Content-Range`, a `200` from
  a server that ignores `Range` sliced here (`Ranged::ignored`) and read
  only as far as the slice ends, refused past the limit, `412` and `416`
  returned, a `200`/`206` of another `ETag` an error; `open`, a `Stream`
  whose body (by length, chunks or to the connection's end) is read as
  it comes (`std::io::Read`, `Stream::chunks`), within the limit and the
  timeouts; `send_with`.
- `Options`: redirects followed (at most 5 by default; `https` to `http`
  refused; `Authorization`, `Cookie`, `Proxy-Authorization` dropped at
  another origin; `303` as `GET`), each target approved by a hook
  (`Options::approve`, `Url`); an address guard on by default
  (`public_only`, `is_public`, `allow`): a host any of whose resolved
  addresses is loopback, private, link-local, shared or multicast (IPv4
  in IPv6 judged as itself) refused, at every hop, and the connection
  made to the address checked.  `send` is as before (no redirect
  followed, no guard).
- A host name is resolved within the request's timeout (on a thread of
  its own); a response is read by its framing, not to the connection's
  end; interim `1xx` responses are passed over; a response's headers are
  at most 64 KiB; a response past the limit is an error that is not
  transient.
- Built against nucleus 0.2.0.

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
