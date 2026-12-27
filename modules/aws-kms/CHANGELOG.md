# Changelog

## Unreleased

## 0.1.4 — 2026-12-27 (preview)

- Built against nucleus 0.5.0 (its crates' requirements raised).

## 0.1.3 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.2 — 2026-12-19 (preview)

- `AwsKms::call` and `AwsKms::context` public, and the stand-in's
  `set_recipient` (a `Decrypt` for an attested recipient), for
  `nucleus-confidential` (PLAN.md §M26 A2).

## 0.1.1 — 2026-12-17 (preview)

- Built against nucleus 0.2.0 (its crates' requirements raised).

## 0.1.0 — 2026-12-16 (preview)

- The root key of a database's keyring kept in AWS KMS
  (`--root-kms aws-kms:<key>`): data keys wrapped by `Encrypt` and
  unwrapped by `Decrypt` under an encryption context of their purpose;
  a stand-in KMS for tests behind the `mock` feature (PLAN.md §M14.30
  K3).
