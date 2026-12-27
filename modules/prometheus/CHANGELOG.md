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

- `/health/primary` and `/health/replica[?lag=<commits>][&lag_seconds=<s>]`:
  the checks a load balancer polls to send writes to a cluster's primary
  and reads to its replicas (PLAN.md §M17.5 R6).
- The Prometheus exporter: `GET /metrics` (text format and OpenMetrics),
  `/health/live` and `/health/ready`, over TLS with the server's
  certificate (PLAN.md §M14.18).
