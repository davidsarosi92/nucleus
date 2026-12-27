# Changelog

## Unreleased

## 0.1.4 — 2026-12-27 (preview)

- Built against nucleus 0.5.0 (its crates' requirements raised).

## 0.1.3 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.2 — 2026-12-19 (preview)

- Built against nucleus 0.3.0 (its crates' requirements raised).

## 0.1.1 — 2026-12-17 (preview)

- Built against nucleus 0.2.0 (its crates' requirements raised).

## 0.1.0 — 2026-12-16 (preview)

- The root key of a database's keyring kept in a PKCS#11 token
  (`--root-kms 'pkcs11:token=<t>;object=<k>?module-path=<lib>&pin-source=<file>'`):
  data keys encrypted in the token by an AES-256 key with AES-GCM, their
  purpose as the additional authenticated data; RFC 7512 URIs; a session
  kept and opened again once when it goes stale (PLAN.md §M14.30 K3).
