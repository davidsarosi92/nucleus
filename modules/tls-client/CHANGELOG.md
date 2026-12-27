# Changelog

## Unreleased

## 0.2.0 — 2026-12-27 (preview)

- Post-quantum key agreement (X25519MLKEM768) with whoever has it, X25519
  and P-256 with the others; the cryptography is AWS-LC's (aws-lc-rs) in
  place of ring's, whose C needs a C compiler for the target (§M30 A13).
- `ClientTls::pinned`: a server known by its certificate's SHA-256;
  `latest_only`: TLS 1.3 alone (§M30 A13).
- `Tls::over`: TLS on any stream, naming protocols (ALPN).  A server
  pinned, or not verified, may show a certificate of X.509's version 1, as
  SQL Server's own is (§M30 A15).
- What a TLS 1.3 session exports for a login bound to it (RFC 9266).

## 0.1.1 — 2026-12-22 (preview)

- On rustls 0.23.49 (it was 0.23.46; 0.23.47 fixed a TLS 1.3 server's
  early data check, GHSA-2mjx-qc3c-rqvc — no nucleus server takes early
  data).  Still ring's cryptography: rustls deprecates ring's provider
  for lacking post-quantum key exchange, a choice left open (PLAN.md
  §M14.25).

## 0.1.0 — 2026-12-22 (preview)

- The Rust client's TLS (`ClientTls`), moved out of `nucleus-tls` into a
  crate of its own under MIT, as the client is: a program reaching a
  server over TLS no longer builds the server's crates (AGPL-3.0-only).
