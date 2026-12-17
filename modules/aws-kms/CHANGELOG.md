# Changelog

## Unreleased

## 0.1.1 — 2026-12-17 (preview)

- Built against nucleus 0.2.0 (its crates' requirements raised).

## 0.1.0 — 2026-12-16 (preview)

- The root key of a database's keyring kept in AWS KMS
  (`--root-kms aws-kms:<key>`): data keys wrapped by `Encrypt` and
  unwrapped by `Decrypt` under an encryption context of their purpose;
  a stand-in KMS for tests behind the `mock` feature (PLAN.md §M14.30
  K3).
