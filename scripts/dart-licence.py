#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only
"""The published Dart package's LICENSE, to standard output: the driver's
(MIT) and the engine's its build hook downloads — COPYRIGHT with the
permission to embed it, the AGPL, the third-party notices.

    scripts/dart-licence.py > LICENSE

In the form Flutter reads (documented with its LicenseRegistry): parts
divided by a line of 80 hyphens, each opening with the names it is for
and an empty line.  So an app's licence page shows the engine's notices
without the app doing anything — what COPYRIGHT asks for.

The Apache License's terms, the same in many crates, are printed once (in
THIRD_PARTY.md's part), for pub.dev takes a LICENSE of 256 KiB at most;
every notice beside them stays.
"""

import os
import re
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def text(path):
    with open(os.path.join(ROOT, path), encoding="utf-8") as f:
        return f.read().strip("\n")


LIMIT = 262144  # pub.dev's, in bytes
TERMS = re.compile(r"[ \t]*TERMS AND CONDITIONS FOR USE, REPRODUCTION.*?END OF TERMS AND CONDITIONS", re.S)


def words(s):
    """[s] but for its layout and how it writes its addresses."""
    return " ".join(s.replace("https://", "http://").split())


def once(crates, printed):
    """[crates] without the Apache License's terms where they are, word for
    word, those in [printed]."""
    terms = words(TERMS.search(printed).group())

    def short(m):
        if words(m.group()) != terms:
            return m.group()
        return "(The terms and conditions of the Apache License 2.0: printed above, in the part THIRD_PARTY.md.)"

    return TERMS.sub(short, crates)


def main():
    with tempfile.TemporaryDirectory() as tmp:
        crates = os.path.join(tmp, "crates.md")
        subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "sbom.py"), "notices", crates],
                       check=True, timeout=600, stdout=sys.stderr)
        parts = [
            ("nucleus_db", text("drivers/dart/LICENSE")),
            ("nucleus (the embedded engine)", text("COPYRIGHT")),
            ("nucleus (the embedded engine)", text("LICENSE")),
            ("nucleus (the embedded engine)", "THIRD_PARTY.md\n\n" + text("THIRD_PARTY.md")),
            ("nucleus (the embedded engine)", once(text(crates), text("THIRD_PARTY.md"))),
        ]
    line = "-" * 80
    for _, body in parts:
        if line in body.split("\n"):
            sys.exit("dart-licence.py: a notice holds the dividing line itself")
    out = f"\n{line}\n".join(f"{name}\n\n{body}" for name, body in parts) + "\n"
    size = len(out.encode())
    if size > LIMIT:
        sys.exit(f"dart-licence.py: {size} bytes, and pub.dev takes {LIMIT}")
    sys.stdout.write(out)


if __name__ == "__main__":
    main()
