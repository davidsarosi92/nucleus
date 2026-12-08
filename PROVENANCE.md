# Where nucleus's code comes from

nucleus is written in its own code.  Little in a database is new, and
nucleus takes many **ideas** from other systems and from papers — but it
does not take their **code**: not copied, and not translated into Rust
either (a translation is a derived work of the original).  This file
says how that is kept, where the record of it is, and how it is
checked, so that anyone can verify it rather than take our word.

## The rule

- **Ideas are taken, credited, and written fresh.**  An algorithm, a
  data layout, a paper's technique, the meaning of a query form or of
  another system's feature: understood, checked against nucleus's
  principles and design, written in nucleus's own code, measured here.
- **Code is not taken** — with the few exceptions below, each agreed
  first, each under a licence compatible with nucleus's, each kept with
  its original notice and listed.
- **What we read.**  To learn what a feature means we read other
  projects' documentation, specifications, papers and tests, and we
  check our answers against theirs (most of nucleus's SQL tests are
  checked against PostgreSQL's answers and errors).  We prefer these to
  other projects' source code; where a step's work did read another
  project's source, the step's notes in `PLAN.md` say so.

## Where the record is

| What | Where |
|---|---|
| Every idea taken: the source (system, paper), what was taken, where it landed in nucleus | [`ACKNOWLEDGEMENTS.md`](ACKNOWLEDGEMENTS.md) |
| The files that did come from elsewhere — generated stemmers, Unicode tables, the Gradle wrapper, a few constants — with source, version and licence, and the licences' texts | [`THIRD_PARTY.md`](THIRD_PARTY.md), and each file's own header |
| Each step's design: what was studied, what was taken and from where, what was measured, what was not taken and why | [`PLAN.md`](PLAN.md), beside the step (§ ids) |
| The design as built, with its sources named | [`DOCS.md`](DOCS.md) |
| How each change came about: small steps, each with its reasons and measurements | the commit history |
| Every file's licence and copyright holder, machine-readable | the SPDX headers and [`REUSE.toml`](REUSE.toml) ([REUSE](https://reuse.software)) |
| The rules themselves, as given to everyone who writes code here, the AI assistant among them | [`CLAUDE.md`](CLAUDE.md) ("Credit what is taken"), [`CONTRIBUTING.md`](CONTRIBUTING.md) |

## How it is checked

Rules are not proof, so these run on every change in CI:

- **Every file's licence** — `reuse lint`: each file says (in its
  header, or in `REUSE.toml`) who holds its copyright and under which
  licence it is, and that licence's text is in `LICENSES/`.
- **Foreign notices** — a scan for copyright lines and licence texts
  that are not nucleus's: a file that carries another holder's notice
  must be one `THIRD_PARTY.md` lists.
- **The records agree** — every `THIRD_PARTY.md` file exists and keeps
  its original notice; every `ACKNOWLEDGEMENTS.md` § id names a step
  that is in `PLAN.md`.

And, at each phase's end and before a release:

- **A similarity scan** (`scripts/similarity.py`) of nucleus's code
  against the projects it owes the most ideas to, and against Rust
  projects in the same fields (where code could most easily have come
  from verbatim) — code against Rust, comments against every language —
  and **ScanCode Toolkit's** scan of every file for licences and
  copyright notices.  The matches found, each looked at, are reported in
  [`docs/similarity.md`](docs/similarity.md) (the latest: 2026-12-08,
  28 projects; comments: none; code: none taken).  A scan finds copied
  and renamed code (95 of 100 disguised pieces in its self-test); it
  cannot find a translation whose comments were rewritten too, which is
  why the rule and the record above come first.

## Written with an AI assistant

nucleus is developed by its author with an AI coding assistant (Claude
Code), under the author's direction and review.  The assistant works
under the same rules as any contributor — [`CLAUDE.md`](CLAUDE.md) is
those rules as given to it — and every borrowing it makes is recorded
the same way.  A language model can, rarely, reproduce text it has
seen; the checks above (the notice scan on every change, the
similarity scan at each phase's end) are there to catch that as they
would catch a person's copying.

## Found something?

If you find code in nucleus that looks taken from elsewhere without
credit, please open an issue (or, if you prefer, write privately as
[`SECURITY.md`](SECURITY.md) says).  We will look at it, and credit,
license or rewrite it.
