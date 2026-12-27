# Changelog

## Unreleased

## 0.1.4 — 2026-12-27 (preview)

- Built against nucleus 0.5.0 (its crates' requirements raised).

## 0.1.3 — 2026-12-21 (preview)

- Built against nucleus 0.4.0 (its crates' requirements raised).

## 0.1.2 — 2026-12-19 (preview)

- Built against nucleus 0.3.0 (its crates' requirements raised).

## 0.1.1 — 2026-12-17 (preview)

- For file sources (nucleus PLAN.md §M24): `S3::get_range` (a ranged
  `GET`, `Range` signed; a `206`, or a store that ignores `Range` sliced
  by `nucleus-http`; past the end empty, no object `None`),
  `S3::get_range_if` (`If-Match` an `ETag`: an error once the object
  changed), `S3::head` (`Object`: size, `ETag`, `Last-Modified`) and
  `S3::list_objects` (ListObjectsV2 without a delimiter, a `Page` of
  objects with `Key`, `Size`, `ETag`, `LastModified` and the next
  continuation token; `max-keys`).  Path-style (a custom endpoint:
  MinIO, R2, …) and virtual-hosted (AWS) addressing as before.
- Built against nucleus 0.2.0.

## 0.1.0 — 2026-12-16 (preview)

- Repositories of backups in S3-compatible object storage
  (`s3://bucket/prefix`), requests signed with AWS Signature Version 4,
  configured by the AWS SDKs' environment variables (PLAN.md §M14.18
  O3b).
