# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: MIT

"""Builds the nucleus-db wheel for this platform: the driver with the
embedded edition's library inside (PLAN.md section M14.23).

    cargo build --release -p nucleus-embedded
    python3 drivers/python/build_wheel.py target/release/libnucleus_embedded.dylib --out dist

One wheel serves every Python 3 version (the library is loaded with
ctypes, not built against Python): py3-none-<platform>.  Without a
library, `pip install drivers/python` still makes the pure-Python wheel
(a server's driver only).  Standard library only.
"""

import argparse
import base64
import hashlib
import os
import re
import subprocess
import sys
import tempfile
import zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
NAME, DIST = "nucleus-db", "nucleus_db"


def version():
    text = open(os.path.join(HERE, "pyproject.toml"), encoding="utf-8").read()
    return re.search(r'^version = "([^"]+)"', text, re.M).group(1)


def kind(lib):
    """The library's format: elf, macho or pe (by its first bytes)."""
    head = open(lib, "rb").read(4)
    if head == b"\x7fELF":
        return "elf"
    if head[:2] == b"MZ":
        return "pe"
    if head in (b"\xcf\xfa\xed\xfe", b"\xce\xfa\xed\xfe", b"\xca\xfe\xba\xbe"):
        return "macho"
    sys.exit(f"build_wheel.py: {lib} is not a shared library (ELF, Mach-O or PE)")


def arch_of(lib, k):
    """The library's processor: x86_64, aarch64 (or arm64 for Mach-O)."""
    b = open(lib, "rb").read(4096)
    if k == "elf":
        machine = int.from_bytes(b[18:20], "little")
        return {62: "x86_64", 183: "aarch64"}.get(machine) or sys.exit(f"{lib}: ELF machine {machine}")
    if k == "macho":
        cpu = int.from_bytes(b[4:8], "little")
        return {0x01000007: "x86_64", 0x0100000C: "arm64"}.get(cpu) or sys.exit(f"{lib}: Mach-O cpu {cpu:#x}")
    pe = int.from_bytes(b[0x3C:0x40], "little")
    machine = int.from_bytes(b[pe + 4:pe + 6], "little")
    return {0x8664: "x86_64", 0xAA64: "aarch64"}.get(machine) or sys.exit(f"{lib}: PE machine {machine:#x}")


def glibc_needed(lib):
    """The newest glibc symbol version the library refers to (as
    auditwheel finds it): the manylinux tag it can claim."""
    found = re.findall(rb"GLIBC_2\.(\d+)", open(lib, "rb").read())
    return max((int(m) for m in found), default=17)


def platform_tag(lib):
    """The wheel's platform tag, from the library's own format — so a
    wheel for another platform is built from its library anywhere."""
    k = kind(lib)
    arch = arch_of(lib, k)
    if k == "macho":
        # Rust's oldest macOS for each architecture, unless told another.
        target = os.environ.get("MACOSX_DEPLOYMENT_TARGET") or ("11.0" if arch == "arm64" else "10.12")
        major, minor = (target.split(".") + ["0"])[:2]
        return f"macosx_{major}_{minor}_{arch}"
    if k == "pe":
        return "win_arm64" if arch == "aarch64" else "win_amd64"
    if b"musl" in open(lib, "rb").read():
        return f"musllinux_1_2_{arch}"
    return f"manylinux_2_{glibc_needed(lib)}_{arch}"


def record_line(name, data):
    digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode()
    return f"{name},sha256={digest},{len(data)}"


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("lib", help="the embedded edition's shared library")
    p.add_argument("--out", default="dist", help="where the wheel goes")
    p.add_argument("--plat", help="the platform tag (default: this machine's)")
    a = p.parse_args()

    v = version()
    plat = a.plat or platform_tag(a.lib)
    lib_name = {"macho": "libnucleus_embedded.dylib", "pe": "nucleus_embedded.dll"}.get(
        kind(a.lib), "libnucleus_embedded.so")
    files = {}
    pkg = os.path.join(HERE, "nucleus")
    for name in sorted(os.listdir(pkg)):
        if name.endswith(".py"):
            files[f"nucleus/{name}"] = open(os.path.join(pkg, name), "rb").read()
    files[f"nucleus/{lib_name}"] = open(a.lib, "rb").read()
    info = f"{DIST}-{v}.dist-info"
    readme = open(os.path.join(HERE, "README.md"), encoding="utf-8").read()
    files[f"{info}/METADATA"] = (
        "Metadata-Version: 2.1\n"
        f"Name: {NAME}\nVersion: {v}\n"
        "Summary: Python driver for the nucleus database, with the embedded edition "
        "(a database in this process)\n"
        "License: MIT AND AGPL-3.0-only\nRequires-Python: >=3.8\n"
        # As pyproject.toml's optional dependencies: Kombu for nucleus.kombu.
        "Provides-Extra: celery\nRequires-Dist: kombu>=5.4; extra == \"celery\"\n"
        "Keywords: database,sql,nucleus,vector,embedded\n"
        # As pyproject.toml's, the engine's licence and kind added.
        + "".join(f"Classifier: {c}\n" for c in (
            "Development Status :: 4 - Beta",
            "Intended Audience :: Developers",
            "License :: OSI Approved :: MIT License",
            "License :: OSI Approved :: GNU Affero General Public License v3",
            "Programming Language :: Python :: 3",
            "Programming Language :: Python :: 3 :: Only",
            "Topic :: Database",
            "Topic :: Database :: Database Engines/Servers",
            "Topic :: Database :: Front-Ends"))
        + "".join(f"Project-URL: {k}, {u}\n" for k, u in (
            ("Homepage", "https://nucleusdb.org/"),
            ("Documentation", "https://nucleusdb.org/docs/drivers/python"),
            ("Source", "https://github.com/davidsarosi92/nucleus/tree/main/drivers/python"),
            ("Issues", "https://github.com/davidsarosi92/nucleus/issues"),
            ("Changelog",
             "https://github.com/davidsarosi92/nucleus/blob/main/drivers/python/CHANGELOG.md")))
        + "Description-Content-Type: text/markdown\n\n" + readme).encode()
    files[f"{info}/WHEEL"] = (
        "Wheel-Version: 1.0\nGenerator: nucleus build_wheel.py\nRoot-Is-Purelib: false\n"
        f"Tag: py3-none-{plat}\n").encode()
    files[f"{info}/LICENSE"] = open(os.path.join(HERE, "LICENSE"), "rb").read()
    # The library inside is the database: AGPL-3.0-only (COPYRIGHT), with
    # the third-party notices it carries (THIRD_PARTY.md).
    for name in ("COPYING", "COPYRIGHT", "THIRD_PARTY.md"):
        src = "LICENSE" if name == "COPYING" else name
        files[f"{info}/{name}"] = open(os.path.join(HERE, "..", "..", src), "rb").read()
    # The third-party crates compiled into the library: their licences'
    # texts and notices (scripts/sbom.py, PLAN.md §M28).
    with tempfile.TemporaryDirectory() as tmp:
        crates = os.path.join(tmp, "THIRD_PARTY_CRATES.md")
        subprocess.run([sys.executable, os.path.join(HERE, "..", "..", "scripts", "sbom.py"),
                        "notices", crates], check=True, timeout=600)
        files[f"{info}/THIRD_PARTY_CRATES.md"] = open(crates, "rb").read()
    record = [record_line(n, d) for n, d in files.items()] + [f"{info}/RECORD,,"]
    files[f"{info}/RECORD"] = ("\n".join(record) + "\n").encode()

    os.makedirs(a.out, exist_ok=True)
    wheel = os.path.join(a.out, f"{DIST}-{v}-py3-none-{plat}.whl")
    with zipfile.ZipFile(wheel, "w", zipfile.ZIP_DEFLATED) as z:
        for name, data in files.items():
            zi = zipfile.ZipInfo(name, date_time=(2000, 1, 1, 0, 0, 0))
            zi.compress_type = zipfile.ZIP_DEFLATED
            # The library executable, the rest readable.
            zi.external_attr = (0o755 if name.endswith(lib_name) else 0o644) << 16
            z.writestr(zi, data)
    print(wheel, os.path.getsize(wheel))


if __name__ == "__main__":
    main()
