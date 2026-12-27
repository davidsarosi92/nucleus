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

- Traces: a span per statement to `/v1/traces`, in the client's trace by
  `traceparent` (a setting or a sqlcommenter comment), sampled as the
  SDKs' variables say.
- The OTLP exporter: the metrics pushed to an OpenTelemetry collector over
  OTLP/HTTP (JSON), configured by `--otlp` or the SDKs' environment
  variables (PLAN.md §M14.18).
