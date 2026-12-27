# Changelog

## Unreleased

## 0.1.4 — 2026-12-27 (preview)

- Built against nucleus 0.5.0 (its crates' requirements raised).

## 0.1.3 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.2 — 2026-12-19 (preview)

- `AzureKeyVault::unchecked`, `call`, `vault` and `key` public, for
  `nucleus-confidential`'s key release (PLAN.md §M26 A2).

## 0.1.1 — 2026-12-17 (preview)

- Built against nucleus 0.2.0 (its crates' requirements raised).

## 0.1.0 — 2026-12-16 (preview)

- The root key of a database's keyring kept in Azure Key Vault
  (`--root-kms azure-kv:<vault>/<key>`): data keys encrypted by the
  vault's RSA key (RSA-OAEP-256) with their purpose bound in, decrypted
  by the version that encrypted them; tokens from a service principal's
  secret, workload identity, or a managed identity; a stand-in Key Vault
  for tests behind the `mock` feature (PLAN.md §M14.30 K3).
