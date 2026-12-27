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

- The root key of a database's keyring kept in Vault's (or OpenBao's)
  Transit engine (`--root-kms vault-transit:[<mount>/]<key>`): data keys
  encrypted and decrypted there with their purpose as associated data; a
  stand-in engine for tests behind the `mock` feature (PLAN.md §M14.30
  K3).
