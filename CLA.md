# nucleus Contributor Licence Agreement

Version 1.0, 2026-12-08

This agreement sets the terms on which the holder of nucleus's copyright
takes contributions to it.  It is signed once and covers all your
contributions, past and future.  Part A is for a person; Part B is for an
organisation whose people contribute.  A summary in plain words is in
[CONTRIBUTING.md](CONTRIBUTING.md); the text below is what counts.

Why it exists: nucleus is one holder's work, offered under the GNU AGPL
version 3 (the database) and MIT (the drivers, the client and the
examples) — and, by the same holder, under other licences, commercial
ones among them.  That holder can offer those licences only for what
they own or are licensed to relicense; this agreement is that licence
for your contributions.  It grants a licence; it transfers nothing — you
keep your copyright.

## Part A — the agreement

### 1. Words used here

- **nucleus**: the software and its documentation at
  <https://github.com/davidsarosi92/nucleus>, and in any other repository
  the Holder names for it, in all its versions.
- **The Holder**: Dávid Sárosi, nucleus's original author and copyright
  holder, and anyone to whom the Holder transfers nucleus, its copyright
  or this agreement (section 9) — each in turn.
- **You**: the person who signs Part A — or, under Part B, the
  organisation that signs it, together with the organisations it
  controls, that control it, or that are under common control with it
  (control: more than half of the votes, or the power to direct its
  management).
- **Contribution**: any work of authorship — code, tests, documentation,
  text, data, designs, a change to an existing work — that You Submit for
  inclusion in nucleus, before or after You sign.
- **Submit**: send to the Holder or to nucleus's repositories in any
  form: a pull request, a commit, a patch, an issue or a comment carrying
  material meant for inclusion, an e-mail.  What You mark in writing as
  "Not a Contribution" when You send it is not Submitted.

### 2. The copyright licence

You grant the Holder a perpetual, worldwide, non-exclusive, free of
charge, royalty-free and irrevocable licence to reproduce, modify, adapt,
translate, prepare works based on, publicly display, publicly perform,
distribute and otherwise use Your Contributions and works based on them;
and to license and sublicense them to others, through any number of
tiers, **under any terms the Holder chooses** — open-source licences,
commercial licences and proprietary licences alike, together with or
instead of the licences nucleus is under when You Submit them.  The
Holder may transfer this licence.

### 3. The patent licence

You grant the Holder, and everyone who receives nucleus or a work based
on it from the Holder or under the Holder's licence, a perpetual,
worldwide, non-exclusive, free of charge, royalty-free and irrevocable
licence to make, have made, use, sell, offer for sale, import and
otherwise transfer Your Contributions and nucleus with them, under every
patent claim You can license that a Contribution infringes — on its own,
or combined with nucleus as it was when You Submitted it.

### 4. Moral rights

Where the law gives You moral rights in a Contribution (to be named, to
object to its changes), You consent to Your Contributions being
modified, adapted, combined with other works and published without Your
name at each use, and You agree, as far as the law allows, not to assert
those rights against the Holder or its licensees so as to hinder what
this agreement permits.  Contributors are named in [AUTHORS](AUTHORS),
unless they ask not to be.

### 5. What You keep

You keep the copyright and any patents in Your Contributions.  You may
use them for any purpose, and license them to anyone, as You wish.

### 6. What You promise

1. Each Contribution is Your own original work, or You have the right
   to Submit it under this agreement.
2. If an employer, a client or anyone else has rights in what You
   create, they have permitted You to Submit Your Contributions under
   this agreement, or they have signed Part B for You.
3. What in a Contribution is not Your own work is marked when You Submit
   it — its source, its licence and its notices — and its licence does
   not conflict with this agreement.
4. You will tell the Holder if any of these stops being true.

### 7. No obligation, no warranty

The Holder need not use any Contribution.  Apart from the promises in
section 6, You give Your Contributions as they are, without warranty of
any kind and without any duty to support them.

### 8. How long

This agreement covers every Contribution You Submit from when You sign,
and every one You Submitted before.  You may end it for later
Contributions by a written notice to the Holder; the licences for those
Submitted before the notice stay.

### 9. Changes and transfer

1. **The Holder may change this agreement** at any time, as the Holder
   alone decides — when nucleus or its copyright passes to a new owner,
   for example, or when the licences nucleus is offered under change.
   The Holder publishes each new version here, decides which version
   applies to new Contributions, and may require You to sign it before
   accepting more of them.
2. A new version applies to the Contributions You Submit after signing
   it.  Those Submitted before stay under the version You signed — whose
   licences, under sections 2 and 3, already allow any terms.
3. **The Holder may transfer this agreement**, and the rights and
   licences it grants, wholly or in part, to anyone — a buyer of
   nucleus, a company the Holder forms, a successor — without further
   consent from You.  Whoever receives it takes the Holder's place in
   it, and may change and transfer it in turn.

### 10. The rest

This is the whole agreement on its subject.  If a part of it cannot be
enforced, the rest stands, and that part applies as far as it can.

## Part B — for an organisation

An organisation whose employees or contractors contribute (so that they
may — section 6.2) signs Part B: it agrees to Part A as **You**, for the
Contributions its people Submit; it names those people (their GitHub
accounts) and a contact; and it keeps that list current, telling the
Holder when someone joins or leaves it.  Its people still sign Part A
(below), which links their accounts.

To sign it, open an issue titled "Organisation CLA" (no details in it);
the Holder arranges the signature privately.

## How to sign Part A

On your first pull request, a check asks you to sign.  Comment on the
pull request, exactly:

    I sign the nucleus CLA, version 1.0

That comment is your signature.  It is recorded — your GitHub account
name and number, the date, the version, the pull request and the
comment's link — in `signatures/cla.json` on this repository's
`cla-signatures` branch, which is public.  When a new version is
published, the check asks for it on your next pull request.  Each author of a pull
request's commits signs (and its co-authors: a commit's
`Co-authored-by:` lines), and the check passes once all have.
