# Changelog

## Unreleased

## 0.1.4 — 2026-12-27 (preview)

- AWS-LC's cryptography (aws-lc-rs) in place of ring's (§M30 A13).

## 0.1.3 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.2 — 2026-12-19 (preview)

- Built against nucleus 0.3.0 (its crates' requirements raised).

## 0.1.1 — 2026-12-17 (preview)

- Built against nucleus 0.2.0 (its crates' requirements raised).

## 0.1.0 — 2026-12-16 (preview)

- The root key of a database's keyring kept in Google Cloud KMS
  (`--root-kms gcp-kms:projects/…/cryptoKeys/<k>`): data keys encrypted
  and decrypted there with their purpose as additional authenticated
  data; tokens from Google's application default credentials (a token
  as it is, a service account's key, gcloud's refresh token, the
  metadata server); a stand-in Cloud KMS for tests behind the `mock`
  feature (PLAN.md §M14.30 K3).
