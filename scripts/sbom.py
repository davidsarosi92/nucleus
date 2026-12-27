#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only
"""What nucleus's packages are built from (PLAN.md §M28): the crates
compiled into what is shipped — `nucleus` and `ncsql` (nucleus-cli), `nucleus-odbc`,
the embedded library (nucleus-embedded), d-os's `nucleus-settings` —
on every target, their licences' texts, a bill of materials, and a
check of every dependency's licence.

    scripts/sbom.py notices <out.md>    the shipped crates' licence texts
                                        and NOTICE files (in every package)
    scripts/sbom.py cyclonedx <out.json> [<version>]
                                        a CycloneDX 1.6 bill of materials
    scripts/sbom.py check               every crate in Cargo.lock under a
                                        licence on the allowed list

The crates' files are read where cargo fetched them (`cargo metadata`'s
manifest paths): run after a build or `cargo fetch --locked`.  The
drivers have no runtime dependencies (the JavaScript package's are for
its build only; Python, Java, Swift, C and C++ none): nothing of theirs
is listed.
"""

import hashlib
import json
import os
import re
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SHIPPED = ["nucleus-cli", "nucleus-embedded", "nucleus-dos-settings", "nucleus-odbc"]
# Licences a dependency may be under (an expression's OR needs one of
# them, AND all): permissive, compatible with AGPL-3.0-only and with the
# drivers' MIT (CLAUDE.md: MIT, BSD, Apache-2.0, zlib, ISC), and these
# met in Cargo.lock: Unicode's data licence, Boost's, the Unlicense,
# CDLA-Permissive-2.0 (webpki-roots' CA list), CC0, the LLVM exception.
ALLOWED = {
    "MIT", "MIT-0", "Apache-2.0", "Apache-2.0 WITH LLVM-exception",
    "BSD-2-Clause", "BSD-3-Clause", "ISC", "Zlib", "Unicode-3.0",
    "Unicode-DFS-2016", "BSL-1.0", "Unlicense", "CDLA-Permissive-2.0",
    "CC0-1.0",
}
NOTICE_FILE = re.compile(r"^(LICEN[CS]E|COPYING|COPYRIGHT|NOTICE|UNLICENSE)([-._].*)?$", re.I)


def cargo(*args):
    return subprocess.run(
        ["cargo", *args], cwd=ROOT, check=True, capture_output=True, text=True, timeout=600
    ).stdout


def metadata():
    return json.loads(cargo("metadata", "--format-version", "1", "--locked"))


def shipped_ids(registry):
    """The (name, version) of every crate from a registry compiled into
    what is shipped, on any target (procedural macros and build-only
    dependencies run at build time and are not shipped).  nucleus's own
    are left out by `registry` (`cargo tree` prints their paths, `/…` or
    `D:\…`)."""
    args = ["tree", "--locked", "--target", "all", "-e", "normal,no-proc-macro",
            "--prefix", "none", "--format", "{p}"]
    for p in SHIPPED:
        args += ["-p", p]
    out = cargo(*args)
    ids = set()
    for line in out.splitlines():
        m = re.match(r"^(\S+) v(\S+)", line.strip())
        if m and (m.group(1), m.group(2)) in registry:
            ids.add((m.group(1), m.group(2)))
    return ids


def registry_packages(meta):
    return {(p["name"], p["version"]): p for p in meta["packages"] if p["source"]}


def checksums():
    text = open(os.path.join(ROOT, "Cargo.lock"), encoding="utf-8").read()
    sums = {}
    for block in text.split("[[package]]"):
        n = re.search(r'^name = "([^"]+)"', block, re.M)
        v = re.search(r'^version = "([^"]+)"', block, re.M)
        c = re.search(r'^checksum = "([0-9a-f]+)"', block, re.M)
        if n and v and c:
            sums[(n.group(1), v.group(1))] = c.group(1)
    return sums


def expression(p):
    e = p.get("license") or ""
    # Old crates' "MIT/Apache-2.0" means OR.
    return re.sub(r"\s*/\s*", " OR ", e).strip()


def allowed(expr):
    """An SPDX expression without parentheses nested deeper than one
    level, as crates write them: OR of ANDs of terms (a term may be
    parenthesised OR)."""
    if not expr:
        return False
    def term_ok(t):
        t = t.strip()
        if t.startswith("(") and t.endswith(")"):
            return any(term_ok(x) for x in re.split(r"\s+OR\s+", t[1:-1]))
        return t in ALLOWED
    # Split on top-level OR.
    depth, parts, cur = 0, [], ""
    for tok in re.split(r"(\(|\)|\s+OR\s+)", expr):
        if tok == "(":
            depth += 1
        elif tok == ")":
            depth -= 1
        if re.fullmatch(r"\s+OR\s+", tok or "") and depth == 0:
            parts.append(cur)
            cur = ""
        else:
            cur += tok
    parts.append(cur)
    return any(all(term_ok(a) for a in re.split(r"\s+AND\s+", part)) for part in parts)


def notice_files(p):
    d = os.path.dirname(p["manifest_path"])
    files = []
    for n in sorted(os.listdir(d)):
        path = os.path.join(d, n)
        if os.path.isfile(path) and NOTICE_FILE.match(n):
            files.append((n, open(path, encoding="utf-8", errors="replace").read().strip()))
    return files


def cmd_notices(out):
    meta = metadata()
    reg = registry_packages(meta)
    ids = sorted(shipped_ids(reg))
    lines = [
        "# Third-party crates in nucleus's programs and libraries",
        "",
        "The crates below are compiled into what nucleus's packages ship (`nucleus`,",
        "`ncsql`, the embedded library, `nucleus-settings`), on every platform; each",
        "is under its own licence, whose text and notices follow, as the crate",
        "carries them.  nucleus's own code and the material in its tree:",
        "`COPYRIGHT` and `THIRD_PARTY.md`.  Generated by `scripts/sbom.py notices`",
        "from `Cargo.lock`.",
        "",
        "| crate | version | licence |",
        "|---|---|---|",
    ]
    for n, v in ids:
        lines.append(f"| {n} | {v} | {expression(reg[(n, v)])} |")
    seen = {}
    missing = []
    for n, v in ids:
        p = reg[(n, v)]
        lines += ["", f"## {n} {v}", "", f"Licence: {expression(p)}."]
        files = notice_files(p)
        if not files:
            # No file in the crate: the text of a licence it offers (MIT
            # first), with its authors as the holders.
            missing.append(f"{n} {v}")
            authors = ", ".join(p.get("authors") or []) or f"the authors of {n}"
            offered = re.findall(r"[A-Za-z0-9.+-]+", expression(p))
            pick = next((x for x in ["MIT", "Apache-2.0", "BSD-3-Clause"] if x in offered), None)
            text_path = os.path.join(ROOT, "LICENSES", f"{pick}.txt") if pick else None
            lines.append(f"The crate carries no licence file; its holders: {authors}.")
            if text_path and os.path.exists(text_path):
                text = open(text_path, encoding="utf-8").read().strip()
                lines += ["", f"{pick} (taken here):", "", "```text", text, "```"]
        for fname, text in files:
            h = hashlib.sha256(text.encode()).hexdigest()
            if h in seen:
                lines += ["", f"`{fname}`: the same text as {seen[h]}'s above."]
                continue
            seen[h] = f"{n} {v} `{fname}`"
            fence = "````" if "```" in text else "```"
            lines += ["", f"`{fname}`:", "", fence + "text", text, fence]
    with open(out, "w", encoding="utf-8") as f:
        f.write("\n".join(lines) + "\n")
    print(f"{out}: {len(ids)} crates", file=sys.stderr)
    for m in missing:
        print(f"note: {m} carries no licence file", file=sys.stderr)


def cmd_cyclonedx(out, version=None):
    meta = metadata()
    reg = registry_packages(meta)
    sums = checksums()
    if version is None:
        version = next(p["version"] for p in meta["packages"] if p["name"] == "nucleus-cli")
    comps = []
    for n, v in sorted(shipped_ids(reg)):
        p = reg[(n, v)]
        c = {
            "type": "library",
            "bom-ref": f"pkg:cargo/{n}@{v}",
            "name": n,
            "version": v,
            "purl": f"pkg:cargo/{n}@{v}",
            "licenses": [{"expression": expression(p)}],
        }
        if (n, v) in sums:
            c["hashes"] = [{"alg": "SHA-256", "content": sums[(n, v)]}]
        if p.get("repository"):
            c["externalReferences"] = [{"type": "vcs", "url": p["repository"]}]
        comps.append(c)
    bom = {
        "bomFormat": "CycloneDX",
        "specVersion": "1.6",
        "version": 1,
        "metadata": {
            "component": {
                "type": "application",
                "bom-ref": f"pkg:generic/nucleus@{version}",
                "name": "nucleus",
                "version": version,
                "licenses": [{"expression": "AGPL-3.0-only AND MIT"}],
                "externalReferences": [
                    {"type": "vcs", "url": "https://github.com/davidsarosi92/nucleus"}
                ],
            },
            "tools": {"components": [{"type": "application", "name": "scripts/sbom.py"}]},
        },
        "components": comps,
        "dependencies": [
            {"ref": f"pkg:generic/nucleus@{version}", "dependsOn": [c["bom-ref"] for c in comps]}
        ],
    }
    with open(out, "w", encoding="utf-8") as f:
        json.dump(bom, f, indent=2, sort_keys=True)
        f.write("\n")
    print(f"{out}: {len(comps)} components", file=sys.stderr)


def cmd_check():
    meta = metadata()
    bad = [(p["name"], p["version"], expression(p)) for p in meta["packages"]
           if p["source"] and not allowed(expression(p))]
    for n, v, e in bad:
        print(f"{n} {v}: licence {e or '(none given)'} not on the allowed list", file=sys.stderr)
    if bad:
        sys.exit(1)
    print(f"sbom: every dependency's licence allowed ({len(registry_packages(meta))} crates)")


def main():
    a = sys.argv[1:]
    if a[:1] == ["notices"] and len(a) == 2:
        cmd_notices(a[1])
    elif a[:1] == ["cyclonedx"] and len(a) in (2, 3):
        cmd_cyclonedx(*a[1:])
    elif a == ["check"]:
        cmd_check()
    else:
        sys.exit(__doc__.split("\n\n")[1])


if __name__ == "__main__":
    main()
