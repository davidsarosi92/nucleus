# Changelog

## 0.1.3 — 2026-12-30 (preview)

(0.1.2 was not published.)

- An entry is encoded when it is written, not at each put, and one put as
  it was is not written (gh #85): with large root entries that was most of
  the cache's time. `frozen: false` is as before, for a `TypePolicy` whose
  `merge` changes `existing` in place. Needs `nucleus_db` 0.1.9.
- The README says what the engine's licence allows a closed app.

## 0.1.1 — 2026-12-29 (preview)

- An example, `example/main.dart`; the sources formatted.

## 0.1.0 — 2026-12-28 (preview)

- `NucleusStore`: the `graphql` package's `Store` over a `MemoryBox`.
