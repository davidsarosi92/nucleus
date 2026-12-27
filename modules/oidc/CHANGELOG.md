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

- The issuer's metadata and keys are fetched within 20 seconds in all
  (`nucleus-http`'s `total`): a login waits for them (nucleus PLAN.md
  §M14.29 S2).

- The issuer's metadata and keys are fetched through `nucleus-http` (the
  HTTP client this module had, now a module of its own).
- First version (nucleus PLAN.md §M14.25): `Oidc`, a `nucleus_server::Bearer`
  checking JWTs (RS*, PS*, ES256, ES384, EdDSA) against a static JWKS or
  the issuer's (discovery); the user claim names the role, a role claim
  grants roles for the session, claims are read-only settings.
