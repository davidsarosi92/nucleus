# Contributing to nucleus

Thank you for wanting to help.  How nucleus is built — its principles,
plan and design — is in [PLAN.md](PLAN.md) and [DOCS.md](DOCS.md); a
change follows the principles first.  Repository content (code, comments,
documents, commit messages) is in English.

The drivers' own repositories (`nucleus-java`, `nucleus-python`, …) are
read-only mirrors of `drivers/` here: a change or an issue for a driver
comes to this repository.

## Licence of contributions: the CLA

nucleus is one copyright holder's work (see [COPYRIGHT](COPYRIGHT) and
[AUTHORS](AUTHORS)): the database under the GNU AGPL version 3 only, the
drivers, the client and the examples under MIT.  So that it stays one
holder's work — which is what lets the holder offer other licences, a
commercial one among them, or pass the whole of it on — a contribution
is accepted only once its authors have signed the
[Contributor Licence Agreement](CLA.md).  In short:

- **You grant a licence; you keep your copyright.**  The holder may use,
  change and distribute your contribution and license it to others under
  any terms — open-source, commercial or proprietary — and the same for
  any patent of yours it practises.
- **It is yours to give.**  You wrote it, or may submit it; if your
  employer has rights in what you write, they agreed (an organisation
  can sign for its people: the CLA's Part B).  What in it came from
  elsewhere is marked, with its licence.
- **Everyone receives it** under the licence of the part of nucleus it is
  in (AGPL-3.0-only or MIT); you are named in AUTHORS.
- **No warranty**, and no duty to support it.
- **The holder may change the CLA and transfer it** — to a buyer of
  nucleus, for example — and decides which version new contributions
  are taken under; what you contributed before stays under the version
  you signed.

You sign once, for all your contributions: on your first pull request a
check (`cla`) asks you to comment

    I sign the nucleus CLA, version 1.0

and records it (`scripts/cla.py`; the signatures are public, on the
`cla-signatures` branch); a new version is asked for the same way.  The CLA's text is what counts; this list only
sums it up.

## Where code comes from

nucleus takes ideas from other systems and papers, credited, and writes
them in its own code; it does not copy or translate other projects'
code ([PROVENANCE.md](PROVENANCE.md)).  A contribution follows the same
rule: an idea you took is credited in
[ACKNOWLEDGEMENTS.md](ACKNOWLEDGEMENTS.md); code from elsewhere comes
only as `CLAUDE.md` ("Credit what is taken") says, agreed first.  A new
code file starts with its SPDX header — `scripts/provenance.py headers`
adds it, with your name added to the copyright line if you want it
there — and `scripts/provenance.py check` and `reuse lint`
(<https://reuse.software>) pass.

## Security

Report vulnerabilities privately — see [SECURITY.md](SECURITY.md).
