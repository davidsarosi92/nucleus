# Changelog

## Unreleased

## 0.1.3 — 2026-12-27 (preview)

- Built against nucleus 0.5.0 (its crates' requirements raised).

## 0.1.2 — 2026-12-21 (preview)

- A test fixed: the CMS envelope's tampering check changed the content's
  last byte, which AES-CBC decrypts to a random pad, valid about one
  time in 256 (seen once on 32-bit Linux in CI); it changes the block
  before now, which spoils the pad every time.

## 0.1.1 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.0 — 2026-12-19 (preview)

- The root key released only to an attested TEE (PLAN.md §M26 A2):
  - `--root-kms attested-aws-kms:<key>`: AWS Nitro Enclaves and KMS's
    `Decrypt` for a recipient.
  - `attested-azure-kv:<vault>/<key>/<version>?maa=…`: SEV-SNP, Azure
    Attestation and Key Vault's `release`.
  - `attested-kbs:<url>/<repository>/<type>/<tag>`: SEV-SNP or TDX and a
    Trustee key broker.
  - Evidence from configfs-tsm or the Nitro Secure Module.
  - `confidential()` for `nucleus server --confidential`.
  - Stand-ins behind the `mock` feature.
