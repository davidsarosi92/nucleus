# Third-party material

nucleus's own code is licensed as `LICENSE` says (AGPL-3.0-only for the
database, MIT for the drivers, client, wire protocol, crypto and
examples).  The files below came from elsewhere, under licences
compatible with those; each keeps its original notice in its header, and
this file carries the licences in full.  How third-party code may come
in at all is set in `CLAUDE.md` ("Credit what is taken").  Ideas taken
from other systems and papers — not their code — are credited in
`ACKNOWLEDGEMENTS.md`.  The same is machine-readable: `REUSE.toml` sets
these files' holders and licences, the few lines inside nucleus's own
files are marked `SPDX-SnippetBegin` … `SPDX-SnippetEnd`, the licences'
texts are in `LICENSES/`, and CI checks it all (`reuse lint`,
`scripts/provenance.py check`; `PROVENANCE.md`).

Runtime and build dependencies (Rust crates, driver packages) are not
listed here: each is fetched with its own licence by its package manager
(`Cargo.lock`, the drivers' lock files).  The crates compiled into
nucleus's programs and libraries travel with them: every package carries
`THIRD_PARTY_CRATES.md`, their licences' texts and notices, made by
`scripts/sbom.py notices`; a release carries their bill of materials
(CycloneDX, `scripts/sbom.py cyclonedx`).

## Code and data in the tree

| What | Where | Source | Licence |
|---|---|---|---|
| Snowball stemmers (generated Rust) and runtime | `crates/sql/src/text/snowball/` | Snowball 3.0.1, <https://snowballstem.org>, `snowball algorithms/<language>.sbl -rust`; only `use` paths changed | BSD-3-Clause (below) |
| Snowball stop-word lists (generated data) | `crates/sql/src/text/stop_words.rs` (by `scripts/gen-stop-words.py`) | Snowball's stop-word lists | BSD-3-Clause (below) |
| Snowball vocabularies (test data, every 40th word) | `crates/sql/tests/data/*_stems.txt` | snowball-data at 381b447 | BSD-3-Clause (below) |
| Unicode break-property tables (generated data) | `crates/sql/src/text/word_breaks.rs`, `crates/sql/src/text/sentence_breaks.rs`, `modules/local-models/src/tokenizer/grapheme_breaks.rs`, `modules/local-models/src/tokenizer/bert_tables.rs` (by `scripts/gen-word-breaks.py`, `scripts/gen-sentence-breaks.py`, `scripts/gen-tokenizer-tables.py`) | Unicode 16 Character Database, <https://www.unicode.org> | Unicode License v3 (below) |
| Unicode break tests (test data) | `crates/sql/tests/data/word_break_test.txt`, `crates/sql/tests/data/sentence_break_test.txt`, `modules/local-models/tests/data/grapheme_break_test.txt` | Unicode Character Database | Unicode License v3 (below) |
| Apache Parquet test files (test data), and what pyarrow reads from them | `modules/files/tests/data/parquet-testing/` (`*.parquet`, `*.csv`, `*.bin`), `modules/files/tests/data/expected/parquet-testing/` | apache/parquet-testing at dd09f35, `data/`, unchanged | Apache-2.0 (below) |
| Gradle wrapper | `drivers/android/gradlew`, `drivers/android/gradlew.bat`, `drivers/android/gradle/wrapper/gradle-wrapper.jar` | Gradle, <https://gradle.org> | Apache-2.0 (below) |
| English stop words (33 words) | `crates/sql/src/text/mod.rs` (`LUCENE_ENGLISH`) | Apache Lucene, `EnglishAnalyzer.ENGLISH_STOP_WORDS_SET` | Apache-2.0 (below) |
| The time zone database (generated data) | `crates/sql/src/tz/tzdata.bin` (by `scripts/gen-tzdata.py` from a compiled zoneinfo directory) | IANA's tz database 2026f, <https://www.iana.org/time-zones> | Public domain (below; `LicenseRef-Public-Domain-tz`) |
| `erf` approximation's coefficients | `crates/kernels/src/neural.rs` (`erf`) | Eigen, <https://eigen.tuxfamily.org> (also XLA's) | MPL-2.0, <https://mozilla.org/MPL/2.0/> (the coefficients only; the code is nucleus's) |
| `expf` polynomial and constants | `crates/kernels/src/neural.rs` (`exp`) | Cephes Math Library, <https://netlib.org/cephes/>; Stephen L. Moshier | Cephes' terms, below (`LicenseRef-Cephes`; the constants only; the code is nucleus's) |

Test expectations produced by running other systems (PostgreSQL 18's
answers in the `.slt` scripts and `modules/pg-compat/tests/`, known-answer
vectors from reference implementations and RFCs) are those systems'
outputs, used to check nucleus's own.

## BSD-3-Clause (Snowball)

```
Copyright (c) 2001, Dr Martin Porter; Copyright (c) 2004,2005, Richard
Boulton; Copyright (c) 2013, Yoshiki Shibukawa; Copyright (c)
2006,2007,2009,2010,2011,2014-2019, Olly Betts.  All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

1. Redistributions of source code must retain the above copyright
   notice, this list of conditions and the following disclaimer.
2. Redistributions in binary form must reproduce the above copyright
   notice, this list of conditions and the following disclaimer in the
   documentation and/or other materials provided with the distribution.
3. Neither the name of the Snowball project nor the names of its
   contributors may be used to endorse or promote products derived from
   this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A
PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER
OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL,
EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO,
PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR
PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF
LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING
NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

## Unicode License v3

```
UNICODE LICENSE V3

COPYRIGHT AND PERMISSION NOTICE

Copyright © 1991-2023 Unicode, Inc.

NOTICE TO USER: Carefully read the following legal agreement. BY
DOWNLOADING, INSTALLING, COPYING OR OTHERWISE USING DATA FILES, AND/OR
SOFTWARE, YOU UNEQUIVOCALLY ACCEPT, AND AGREE TO BE BOUND BY, ALL OF THE
TERMS AND CONDITIONS OF THIS AGREEMENT. IF YOU DO NOT AGREE, DO NOT
DOWNLOAD, INSTALL, COPY, DISTRIBUTE OR USE THE DATA FILES OR SOFTWARE.

Permission is hereby granted, free of charge, to any person obtaining a
copy of data files and any associated documentation (the "Data Files") or
software and any associated documentation (the "Software") to deal in the
Data Files or Software without restriction, including without limitation
the rights to use, copy, modify, merge, publish, distribute, and/or sell
copies of the Data Files or Software, and to permit persons to whom the
Data Files or Software are furnished to do so, provided that either (a)
this copyright and permission notice appear with all copies of the Data
Files or Software, or (b) this copyright and permission notice appear in
associated Documentation.

THE DATA FILES AND SOFTWARE ARE PROVIDED "AS IS", WITHOUT WARRANTY OF ANY
KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT OF
THIRD PARTY RIGHTS.

IN NO EVENT SHALL THE COPYRIGHT HOLDER OR HOLDERS INCLUDED IN THIS NOTICE
BE LIABLE FOR ANY CLAIM, OR ANY SPECIAL INDIRECT OR CONSEQUENTIAL DAMAGES,
OR ANY DAMAGES WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS,
WHETHER IN AN ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION,
ARISING OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THE DATA
FILES OR SOFTWARE.

Except as contained in this notice, the name of a copyright holder shall
not be used in advertising or otherwise to promote the sale, use or other
dealings in these Data Files or Software without prior written
authorization of the copyright holder.
```

## Apache License 2.0

```
                              Apache License
                        Version 2.0, January 2004
                     http://www.apache.org/licenses/

TERMS AND CONDITIONS FOR USE, REPRODUCTION, AND DISTRIBUTION

1. Definitions.

   "License" shall mean the terms and conditions for use, reproduction,
   and distribution as defined by Sections 1 through 9 of this document.

   "Licensor" shall mean the copyright owner or entity authorized by
   the copyright owner that is granting the License.

   "Legal Entity" shall mean the union of the acting entity and all
   other entities that control, are controlled by, or are under common
   control with that entity. For the purposes of this definition,
   "control" means (i) the power, direct or indirect, to cause the
   direction or management of such entity, whether by contract or
   otherwise, or (ii) ownership of fifty percent (50%) or more of the
   outstanding shares, or (iii) beneficial ownership of such entity.

   "You" (or "Your") shall mean an individual or Legal Entity
   exercising permissions granted by this License.

   "Source" form shall mean the preferred form for making modifications,
   including but not limited to software source code, documentation
   source, and configuration files.

   "Object" form shall mean any form resulting from mechanical
   transformation or translation of a Source form, including but
   not limited to compiled object code, generated documentation,
   and conversions to other media types.

   "Work" shall mean the work of authorship, whether in Source or
   Object form, made available under the License, as indicated by a
   copyright notice that is included in or attached to the work
   (an example is provided in the Appendix below).

   "Derivative Works" shall mean any work, whether in Source or Object
   form, that is based on (or derived from) the Work and for which the
   editorial revisions, annotations, elaborations, or other modifications
   represent, as a whole, an original work of authorship. For the purposes
   of this License, Derivative Works shall not include works that remain
   separable from, or merely link (or bind by name) to the interfaces of,
   the Work and Derivative Works thereof.

   "Contribution" shall mean any work of authorship, including
   the original version of the Work and any modifications or additions
   to that Work or Derivative Works thereof, that is intentionally
   submitted to Licensor for inclusion in the Work by the copyright owner
   or by an individual or Legal Entity authorized to submit on behalf of
   the copyright owner. For the purposes of this definition, "submitted"
   means any form of electronic, verbal, or written communication sent
   to the Licensor or its representatives, including but not limited to
   communication on electronic mailing lists, source code control systems,
   and issue tracking systems that are managed by, or on behalf of, the
   Licensor for the purpose of discussing and improving the Work, but
   excluding communication that is conspicuously marked or otherwise
   designated in writing by the copyright owner as "Not a Contribution."

   "Contributor" shall mean Licensor and any individual or Legal Entity
   on behalf of whom a Contribution has been received by Licensor and
   subsequently incorporated within the Work.

2. Grant of Copyright License. Subject to the terms and conditions of
   this License, each Contributor hereby grants to You a perpetual,
   worldwide, non-exclusive, no-charge, royalty-free, irrevocable
   copyright license to reproduce, prepare Derivative Works of,
   publicly display, publicly perform, sublicense, and distribute the
   Work and such Derivative Works in Source or Object form.

3. Grant of Patent License. Subject to the terms and conditions of
   this License, each Contributor hereby grants to You a perpetual,
   worldwide, non-exclusive, no-charge, royalty-free, irrevocable
   (except as stated in this section) patent license to make, have made,
   use, offer to sell, sell, import, and otherwise transfer the Work,
   where such license applies only to those patent claims licensable
   by such Contributor that are necessarily infringed by their
   Contribution(s) alone or by combination of their Contribution(s)
   with the Work to which such Contribution(s) was submitted. If You
   institute patent litigation against any entity (including a
   cross-claim or counterclaim in a lawsuit) alleging that the Work
   or a Contribution incorporated within the Work constitutes direct
   or contributory patent infringement, then any patent licenses
   granted to You under this License for that Work shall terminate
   as of the date such litigation is filed.

4. Redistribution. You may reproduce and distribute copies of the
   Work or Derivative Works thereof in any medium, with or without
   modifications, and in Source or Object form, provided that You
   meet the following conditions:

   (a) You must give any other recipients of the Work or
       Derivative Works a copy of this License; and

   (b) You must cause any modified files to carry prominent notices
       stating that You changed the files; and

   (c) You must retain, in the Source form of any Derivative Works
       that You distribute, all copyright, patent, trademark, and
       attribution notices from the Source form of the Work,
       excluding those notices that do not pertain to any part of
       the Derivative Works; and

   (d) If the Work includes a "NOTICE" text file as part of its
       distribution, then any Derivative Works that You distribute must
       include a readable copy of the attribution notices contained
       within such NOTICE file, excluding those notices that do not
       pertain to any part of the Derivative Works, in at least one
       of the following places: within a NOTICE text file distributed
       as part of the Derivative Works; within the Source form or
       documentation, if provided along with the Derivative Works; or,
       within a display generated by the Derivative Works, if and
       wherever such third-party notices normally appear. The contents
       of the NOTICE file are for informational purposes only and
       do not modify the License. You may add Your own attribution
       notices within Derivative Works that You distribute, alongside
       or as an addendum to the NOTICE text from the Work, provided
       that such additional attribution notices cannot be construed
       as modifying the License.

   You may add Your own copyright statement to Your modifications and
   may provide additional or different license terms and conditions
   for use, reproduction, or distribution of Your modifications, or
   for any such Derivative Works as a whole, provided Your use,
   reproduction, and distribution of the Work otherwise complies with
   the conditions stated in this License.

5. Submission of Contributions. Unless You explicitly state otherwise,
   any Contribution intentionally submitted for inclusion in the Work
   by You to the Licensor shall be under the terms and conditions of
   this License, without any additional terms or conditions.
   Notwithstanding the above, nothing herein shall supersede or modify
   the terms of any separate license agreement you may have executed
   with Licensor regarding such Contributions.

6. Trademarks. This License does not grant permission to use the trade
   names, trademarks, service marks, or product names of the Licensor,
   except as required for reasonable and customary use in describing the
   origin of the Work and reproducing the content of the NOTICE file.

7. Disclaimer of Warranty. Unless required by applicable law or
   agreed to in writing, Licensor provides the Work (and each
   Contributor provides its Contributions) on an "AS IS" BASIS,
   WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or
   implied, including, without limitation, any warranties or conditions
   of TITLE, NON-INFRINGEMENT, MERCHANTABILITY, or FITNESS FOR A
   PARTICULAR PURPOSE. You are solely responsible for determining the
   appropriateness of using or redistributing the Work and assume any
   risks associated with Your exercise of permissions under this License.

8. Limitation of Liability. In no event and under no legal theory,
   whether in tort (including negligence), contract, or otherwise,
   unless required by applicable law (such as deliberate and grossly
   negligent acts) or agreed to in writing, shall any Contributor be
   liable to You for damages, including any direct, indirect, special,
   incidental, or consequential damages of any character arising as a
   result of this License or out of the use or inability to use the
   Work (including but not limited to damages for loss of goodwill,
   work stoppage, computer failure or malfunction, or any and all
   other commercial damages or losses), even if such Contributor
   has been advised of the possibility of such damages.

9. Accepting Warranty or Additional Liability. While redistributing
   the Work or Derivative Works thereof, You may choose to offer,
   and charge a fee for, acceptance of support, warranty, indemnity,
   or other liability obligations and/or rights consistent with this
   License. However, in accepting such obligations, You may act only
   on Your own behalf and on Your sole responsibility, not on behalf
   of any other Contributor, and only if You agree to indemnify,
   defend, and hold each Contributor harmless for any liability
   incurred by, or claims asserted against, such Contributor by reason
   of your accepting any such warranty or additional liability.

END OF TERMS AND CONDITIONS
```

## Cephes Mathematical Library

The terms, as the library's distribution on Netlib states them
(<https://netlib.org/cephes/readme>; also `LICENSES/LicenseRef-Cephes.txt`):

```
   Some software in this archive may be from the book _Methods and
Programs for Mathematical Functions_ (Prentice-Hall or Simon & Schuster
International, 1989) or from the Cephes Mathematical Library, a
commercial product. In either event, it is copyrighted by the author.
What you see here may be used freely but it comes with no support or
guarantee.

   Stephen L. Moshier
```

## The time zone database (tz)

In the public domain, as its `LICENSE` file states
(also `LICENSES/LicenseRef-Public-Domain-tz.txt`):

```
Unless specified below, all files in the tz code and data (including
this LICENSE file) are in the public domain.
```

## Mozilla Public License 2.0 (Eigen)

Its text is in `LICENSES/MPL-2.0.txt` (and at
<https://mozilla.org/MPL/2.0/>).
