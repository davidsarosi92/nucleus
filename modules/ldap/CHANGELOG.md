# Changelog

## Unreleased

## 0.1.5 — 2026-12-27 (preview)

- Post-quantum key agreement (X25519MLKEM768) with whoever has it, X25519
  and P-256 with the others; the cryptography is AWS-LC's (aws-lc-rs) in
  place of ring's, whose C needs a C compiler for the target (§M30 A13).

## 0.1.4 — 2026-12-22 (preview)

- On rustls 0.23.49 (it was 0.23.46; 0.23.47 fixed a TLS 1.3 server's
  early data check, GHSA-2mjx-qc3c-rqvc — no nucleus server takes early
  data).  Still ring's cryptography: rustls deprecates ring's provider
  for lacking post-quantum key exchange, a choice left open (PLAN.md
  §M14.25).

## 0.1.3 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.2 — 2026-12-19 (preview)

- Built against nucleus 0.3.0 (its crates' requirements raised).

## 0.1.1 — 2026-12-17 (preview)

- Built against nucleus 0.2.0 (its crates' requirements raised).

## 0.1.0 — 2026-12-16 (preview)

- First version (nucleus PLAN.md §M14.25): `Ldap`, a
  `nucleus_server::Directory` — simple bind as a DN template's, or search
  (anonymous or as an account) and bind; `ldaps://` and StartTLS.
