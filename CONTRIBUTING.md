# Contributing to nucleus

Thank you for wanting to help.  How nucleus is built — its principles,
plan and design — is in [PLAN.md](PLAN.md) and [DOCS.md](DOCS.md); a
change follows the principles first.  Repository content (code, comments,
documents, commit messages) is in English.

## Licence of contributions

nucleus is one copyright holder's work (see [COPYRIGHT](COPYRIGHT) and
[AUTHORS](AUTHORS)): the database under the GNU AGPL version 3 only, the
drivers and examples under MIT.  So that it stays one holder's work —
which is what lets the holder offer other licences, a commercial one
among them, or pass the whole of it on — a contribution is accepted only
under these terms, which you agree to by submitting it (a pull request,
a patch, an issue's code):

1. **It is yours to give.**  You wrote it, or you have the right to
   submit it under these terms; if your employer has rights to what you
   write, they have agreed.  Its parts under another licence are marked,
   with their notices, and that licence is compatible with the part of
   nucleus it goes to.
2. **The licence you grant.**  You grant the copyright holder of nucleus
   and its successors and assigns a perpetual, worldwide, non-exclusive,
   royalty-free, irrevocable licence to use, copy, modify, publish,
   distribute, sublicense and relicense your contribution, under any
   terms — open-source, commercial or proprietary — with or without
   nucleus, and to transfer this licence.  You grant the same for any
   patent of yours that the contribution practises.
3. **What you keep.**  You keep your copyright in your contribution, and
   you are named in AUTHORS.  Everyone receives your contribution under
   the licence of the part of nucleus it is in (AGPL-3.0-only or MIT).
4. **No warranty.**  You give it as it is, without warranty or support.

Each commit ends with a `Signed-off-by: Name <address>` line (`git commit
-s`), stating that you agree to these terms for it.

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
