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
"""

import os
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def text(path):
    with open(os.path.join(ROOT, path), encoding="utf-8") as f:
        return f.read().strip("\n")


def main():
    with tempfile.TemporaryDirectory() as tmp:
        crates = os.path.join(tmp, "crates.md")
        subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "sbom.py"), "notices", crates],
                       check=True, timeout=600, stdout=sys.stderr)
        parts = [
            ("nucleus_db", text("drivers/dart/LICENSE")),
            ("nucleus (the embedded engine)", text("COPYRIGHT")),
            ("nucleus (the embedded engine)", text("LICENSE")),
            ("nucleus (the embedded engine)", text("THIRD_PARTY.md")),
            ("nucleus (the embedded engine)", text(crates)),
        ]
    line = "-" * 80
    for _, body in parts:
        if line in body.split("\n"):
            sys.exit("dart-licence.py: a notice holds the dividing line itself")
    sys.stdout.write(f"\n{line}\n".join(f"{name}\n\n{body}" for name, body in parts) + "\n")


if __name__ == "__main__":
    main()
