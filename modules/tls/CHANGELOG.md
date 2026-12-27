# Changelog

## Unreleased

## 0.2.0 — 2026-12-27 (preview)

- Post-quantum key agreement (X25519MLKEM768) with whoever has it, X25519
  and P-256 with the others; the cryptography is AWS-LC's (aws-lc-rs) in
  place of ring's, whose C needs a C compiler for the target (§M30 A13).
- `ServerTls::accepting_peers`: other servers known by a certificate of an
  authority of their own (§M30 A13), told apart from clients' certificates.
- What a TLS 1.3 session exports for a login bound to it (RFC 9266).

## 0.1.6 — 2026-12-24 (preview)

- A test that a statement stops when its client is gone, over TLS
  (nucleus gh #68); the module itself is as it was.

## 0.1.5 — 2026-12-23 (preview)

- Tests: an idle TLS connection is not taken for one its server ended
  (what a pool asks before it lends one).  No change to the module.

## 0.1.4 — 2026-12-22 (preview)

- `ClientTls` moved to `nucleus-tls-client` (MIT), re-exported here:
  code naming `nucleus_tls::ClientTls` builds as before.

## 0.1.3 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.2 — 2026-12-19 (preview)

- Built against nucleus 0.3.0 (its crates' requirements raised).

## 0.1.1 — 2026-12-17 (preview)

- Built against nucleus 0.2.0 (its crates' requirements raised).

## 0.1.0 — 2026-12-16 (preview)

- Tested: a replica following its primary, and a cluster member asking
  another, over TLS with client certificates (PLAN.md §M17.5 R6c).
- `accept_offering`: a handshake offering ALPN protocols (`h2` for
  gRPC), the one chosen returned; a configuration kept per list offered
  (nucleus PLAN.md §M16.6b P1).
- First version (nucleus PLAN.md §M14.25): `ServerTls` for the server's
  front ends (`ncp` and PostgreSQL's), `ClientTls` for the Rust client —
  verified against Mozilla's roots or a CA of one's own, or unverified;
  client certificates both ways (mutual TLS), the verified one's common
  name in `TlsInfo::client_name`; the server certificate's
  `tls-server-end-point` value in `TlsInfo::channel_binding` (the client
  side's in `nucleus_client::Secured`), for SCRAM-SHA-256-PLUS.
