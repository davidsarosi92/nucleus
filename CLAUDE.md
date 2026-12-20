# nucleus — notes for Claude

The plan, its north-star principles and the milestones are in `PLAN.md`;
the design as built is in `DOCS.md`.  The principles come first: a
feature that conflicts with one gives way.

## Where speed comes from: look at prior art, then think

When something has to be faster, look beyond this repository before
inventing:

- **Mathematical and numerical libraries** (BLAS / LAPACK, Eigen, numpy,
  libdivide, SIMD libraries, hashing and compression libraries) — their
  kernels, data layouts and tricks are a source of technique.
- **Algorithms and mathematical models.**  Many engine problems are
  optimization problems in disguise — join ordering, cost models,
  scheduling, memory and cache use, partitioning, compression — and
  have known formulations and solvers (dynamic programming, linear and
  integer programming, graph algorithms, probabilistic data structures,
  cache-oblivious and external-memory algorithms).  Name the problem,
  find its model.
- **Programming models** — vectorization, morsel-driven parallelism,
  expression templates, code generation, lock-free structures.
- **Other database engines** (DuckDB, ClickHouse, HyPer / Umbra, Velox,
  PostgreSQL, SQLite, RocksDB, CockroachDB, …) and their papers.

These are for ideas, not copying: understand why a technique works,
check it against nucleus's principles and its own design, measure it
here, and make it better where we can.  Record what was taken, from
where, and what was measured — or why it was not taken — in `PLAN.md`
beside the step (as §M14.20 V13 does).

## Credit what is taken: ideas and code

**Ideas** — an algorithm, a data layout, a query form's meaning, a
paper's technique — are written fresh, in nucleus's own code.  Credit
them where the step is recorded (`PLAN.md`, as above), where the feature
is described (`DOCS.md`), in the commit message, and in
`ACKNOWLEDGEMENTS.md` (one line: the source, what was taken, where).

**Code** is not copied — not translated into Rust either: a translation
is a derived work of the original.  Where code must come from elsewhere
(agreed with the user first), it comes only under a licence compatible
with AGPL-3.0 (MIT, BSD, Apache-2.0, zlib, ISC — or MIT-compatible for
the drivers, client and the other MIT parts), and:

- the file keeps the original's copyright line and licence (an
  `SPDX-License-Identifier` header), and says where it came from (project,
  version or commit, path);
- `THIRD_PARTY.md` lists it — file, source, licence — and carries the
  licence text; Apache-2.0 sources' `NOTICE` text is kept there too;
  `COPYRIGHT`'s "Third-party material" names it as well;
- `REUSE.toml` sets its notice (`precedence = "override"`), or, for a
  few lines inside a file of ours, `SPDX-SnippetBegin` … `SPDX-SnippetEnd`
  mark them; its licence's text is in `LICENSES/`;
- the commit message names it.

Every code file of nucleus's own starts with its SPDX header (holder and
licence: MIT under the parts `COPYRIGHT` names, AGPL-3.0-only elsewhere):
`scripts/provenance.py headers` adds it to new files, and
`scripts/provenance.py check` (in `scripts/precheck.sh` and CI, with
`reuse lint`) fails without it — and on another holder's notice in a
file `THIRD_PARTY.md` does not list.  How all this is shown to others:
`PROVENANCE.md`.

Reading another project's documentation and tests to learn what a
feature means is fine; checking answers against another system (as
against PostgreSQL) is fine; reading its source to write ours is the
grey zone — prefer its documentation and papers, and when its source
was read, say so in `PLAN.md`.

## Say since when: notes on versions in the documentation

The website shows the documentation by series (0.3, 0.2), one for all the
releases of a series: what differs between them is in the text.  When a
change reaches users — a statement, an option, a function, a default, a
limit, an API — write a note where `DOCS.md` (or `docs/*.md`, a driver's
README) describes it, in the same commit, as a quote of its own that
opens so:

```
> **New in 0.3.1.** `nc_place` takes a list of regions.
```

`New`, `Changed`, `Deprecated` or `Removed`, `in`, the version it will be
released in (the one `CHANGELOG.md`'s "Unreleased" becomes), a full stop
— the website recognizes exactly that form.  One or two sentences: what
differs for who uses it, for `Changed` also how it was.  Not for what
nobody outside sees (internals, speed alone, tests), nor for a fix that
makes it do what was already written; those are `CHANGELOG.md`'s, where
every change goes as before.  If the version changes before the release,
the notes change with it.

## Before a push

Run `scripts/precheck.sh` (about 5 minutes; `--quick` skips the wasm
tests): it checks what CI checks on the platforms this Mac does not run
(Windows, 32-bit Linux, WASI, Android, iOS) and runs the wasm job's
tests.  Most CI failures were caught by nothing else locally.
