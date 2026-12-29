#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only
"""The licence notices in a built package (PLAN.md §M28, "licence notices
in every package").

    scripts/package-notices.py database|driver|both <package>...

Each package is opened — a directory (an XCFramework), a .tar.gz / .tgz
(the archives, npm's package), a .zip / .whl / .jar / .aar (an AAR's
classes.jar too), a .deb, an .rpm, an .msi (unpacked by msiexec's
administrative install on Windows, msitools' msiextract elsewhere), a
macOS .pkg (pkgutil --expand-full), or
`docker:<image>` (its file system, exported) — and its files are searched by their text, not their names
(the .deb puts all three in one `copyright`):

- database (the AGPL-3.0-only code inside): the AGPL's text, COPYRIGHT
  (its section 7(b) term and its permission to embed), THIRD_PARTY.md and
  THIRD_PARTY_CRATES.md (the licences of the crates compiled in);
- driver (MIT code alone): the MIT licence's text;
- both: all of these (a driver with the database inside: the wheel, the
  npm package, the AAR).

Exit 1, naming what each package lacks.
"""

import io
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import zipfile

MARKS = {
    "the AGPL's text (LICENSE)": b"GNU AFFERO GENERAL PUBLIC LICENSE",
    "COPYRIGHT (its section 7(b) term)": b"Additional term (GNU AGPL version 3, section 7(b))",
    "COPYRIGHT (its permission to embed)": b"Additional permission (GNU AGPL version 3, section 7): embedding",
    "THIRD_PARTY.md": b"# Third-party material",
    "THIRD_PARTY_CRATES.md (scripts/sbom.py)": b"# Third-party crates in nucleus's programs and libraries",
    # (In two pieces: this file is not a copy of the licence.)
    "the MIT licence's text": b"Permission is hereby " + b"granted, free of charge",
}
NEEDS = {
    "database": [m for m in MARKS if "MIT" not in m],
    "driver": ["the MIT licence's text"],
}
NEEDS["both"] = NEEDS["database"] + NEEDS["driver"]
# Files larger than this are not notices (libraries, binaries).
BIG = 4 << 20


def texts_of_zip(data, found):
    with zipfile.ZipFile(io.BytesIO(data)) as z:
        for i in z.infolist():
            if i.is_dir():
                continue
            if i.filename.endswith((".jar", ".aar")):
                texts_of_zip(z.read(i), found)
            elif i.file_size <= BIG:
                scan(z.read(i), found)


def texts_of_tar(f, found):
    with tarfile.open(fileobj=f, mode="r:*") as t:
        for m in t:
            if m.isfile() and m.size <= BIG:
                scan(t.extractfile(m).read(), found)


def texts_of_cpio(data, found):
    """The "newc" cpio format (rpm2cpio's)."""
    at = 0
    while at + 110 <= len(data):
        h = data[at : at + 110]
        if h[:6] not in (b"070701", b"070702"):
            break
        size = int(h[54:62], 16)
        namesize = int(h[94:102], 16)
        name_end = at + 110 + namesize
        name = data[at + 110 : name_end - 1]
        start = (name_end + 3) & ~3
        if name == b"TRAILER!!!":
            break
        if size <= BIG:
            scan(data[start : start + size], found)
        at = (start + size + 3) & ~3


def texts_of_deb(data, found):
    """An ar archive: its data.tar.*."""
    if not data.startswith(b"!<arch>\n"):
        raise ValueError("not a .deb (ar) archive")
    at = 8
    while at + 60 <= len(data):
        name = data[at : at + 16].decode().strip().rstrip("/")
        size = int(data[at + 48 : at + 58].decode().strip())
        body = data[at + 60 : at + 60 + size]
        if name.startswith("data.tar"):
            texts_of_tar(io.BytesIO(body), found)
        at += 60 + size + (size & 1)


def texts_of_rpm(path, found):
    if shutil.which("rpm2cpio"):
        out = subprocess.run(["rpm2cpio", path], check=True, capture_output=True, timeout=300).stdout
        texts_of_cpio(out, found)
    elif shutil.which("bsdtar"):
        out = subprocess.run(
            ["bsdtar", "-cf", "-", "--format", "ustar", "@" + path],
            check=True, capture_output=True, timeout=300,
        ).stdout
        texts_of_tar(io.BytesIO(out), found)
    else:
        raise RuntimeError("neither rpm2cpio nor bsdtar to open an .rpm")


def texts_of_image(image, found):
    run = lambda *a: subprocess.run(a, check=True, capture_output=True, timeout=600).stdout
    box = run("docker", "create", image).decode().strip()
    try:
        texts_of_tar(io.BytesIO(run("docker", "export", box)), found)
    finally:
        subprocess.run(["docker", "rm", box], capture_output=True, timeout=120)


def texts_of_msi(path, found):
    with tempfile.TemporaryDirectory() as d:
        if os.name == "nt":
            subprocess.run(
                ["msiexec", "/a", os.path.abspath(path), "/qn", "TARGETDIR=" + d],
                check=True, timeout=600,
            )
        elif shutil.which("msiextract"):
            subprocess.run(["msiextract", "-C", d, path], check=True, capture_output=True, timeout=600)
        else:
            raise RuntimeError("neither msiexec nor msiextract to open an .msi")
        texts_of_dir(d, found)


def texts_of_pkg(path, found):
    with tempfile.TemporaryDirectory() as d:
        out = os.path.join(d, "x")
        subprocess.run(["pkgutil", "--expand-full", path, out], check=True, capture_output=True, timeout=600)
        texts_of_dir(out, found)


def texts_of_dir(top, found):
    for d, _, names in os.walk(top):
        for n in names:
            p = os.path.join(d, n)
            if os.path.getsize(p) <= BIG:
                with open(p, "rb") as f:
                    scan(f.read(), found)


def scan(data, found):
    for what, mark in MARKS.items():
        if mark in data:
            found.add(what)


def notices(package):
    found = set()
    if package.startswith("docker:"):
        texts_of_image(package[len("docker:") :], found)
    elif os.path.isdir(package):
        texts_of_dir(package, found)
    elif package.endswith((".tar.gz", ".tgz", ".tar")):
        with open(package, "rb") as f:
            texts_of_tar(f, found)
    elif package.endswith((".zip", ".whl", ".jar", ".aar")):
        with open(package, "rb") as f:
            texts_of_zip(f.read(), found)
    elif package.endswith(".deb"):
        with open(package, "rb") as f:
            texts_of_deb(f.read(), found)
    elif package.endswith(".rpm"):
        texts_of_rpm(package, found)
    elif package.endswith(".msi"):
        texts_of_msi(package, found)
    elif package.endswith(".pkg"):
        texts_of_pkg(package, found)
    else:
        raise ValueError(f"{package}: not a kind of package this opens")
    return found


def main():
    if len(sys.argv) < 3 or sys.argv[1] not in NEEDS:
        sys.exit(__doc__.split("\n\n")[1])
    kind, packages = sys.argv[1], sys.argv[2:]
    bad = 0
    for p in packages:
        try:
            found = notices(p)
        except Exception as e:  # noqa: BLE001 — named, then counted as a failure
            print(f"{p}: cannot open it: {e}", file=sys.stderr)
            bad += 1
            continue
        missing = [w for w in NEEDS[kind] if w not in found]
        if missing:
            print(f"{p}: lacks {', '.join(missing)}", file=sys.stderr)
            bad += 1
        else:
            print(f"{p}: {kind}'s notices there")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
