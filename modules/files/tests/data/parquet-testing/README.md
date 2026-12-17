# Apache Parquet's test files

The `.parquet`, `.csv` and `.bin` files here are copied unchanged from
Apache Parquet's `parquet-testing` repository, its `data/` directory:

- repository: <https://github.com/apache/parquet-testing>
- commit: `dd09f3582a7aa86ad6cc6d8445972c845b7b9698` (2026-12-14)
- copyright: The Apache Software Foundation
- licence: Apache License 2.0 (`LICENSES/Apache-2.0.txt` at the
  repository's root; `REUSE.toml` and `THIRD_PARTY.md` list them)

What each file holds is described in that repository's
`data/README.md` and in the `.md` files beside some of them; the tests in
`../../parquet.rs` quote what they check.  The `*_expect.csv` files are
the values parquet-testing documents for the delta-encoded files.

`../expected/parquet-testing/*.tsv` are what pyarrow (the reference
reader) reads from these files, written by `../../gen_expected.py`; they
are derived from these files and carry their licence.
