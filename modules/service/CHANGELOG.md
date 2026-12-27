# Changelog

## Unreleased

## 0.1.1 — 2026-12-27 (preview)

- Built against nucleus 0.5.0 (its crates' requirements raised).

## 0.1.0 — 2026-12-16 (preview)

- nucleus as a Windows service (PLAN.md §M14.35 SV3): `run` under the
  Service Control Manager's dispatcher, its status reported (running,
  stopping, stopped with an exit code); services installed (a virtual
  account, failure actions for crashes only), queried, started, stopped
  and removed.
