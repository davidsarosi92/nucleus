#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only
"""The versions of nucleus's parts and which work with which (PLAN.md §M28
D1), read from where each is kept — the manifests (`Cargo.toml`,
`package.json`, `pyproject.toml`, `pom.xml`, ...) and the constants the
code checks (the protocol's, the store's, the extension API's) — never
written by hand.

    compat.py json [<ref>]       the versions in the tree (or at a tag), as JSON
    compat.py docs <out.md>      docs/compatibility.md: this tree's versions
    compat.py docs --check <md>  fails if <md> is not what `docs` writes
    compat.py check              the tree's versions agree with one another
    compat.py matrix <md> <json> every release tag and the tree: what works with what
    compat.py release <tag>      before a release: each part changed since the
                                 last release raised its version enough, and
                                 its changelog names it; prints the release
                                 notes' part on versions and formats
    compat.py oldest-server      the oldest release tag every network driver
                                 of the tree claims (nothing: none released)

The rules (semantic versioning, with Cargo's reading of 0.y.z: y is the
breaking digit, z the rest) are in docs/compatibility.md.
"""

import json
import os
import re
import subprocess
import sys
import tomllib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

# A driver reads every protocol version from 1 on: it asks for its own, the
# server answers with the lower of the two, and the driver leaves out what
# the answer lacks (PLAN.md D15).
DRIVER_OLDEST_PROTOCOL = 1

# The drivers: where each keeps its version and the protocol version it
# speaks.  `uses` — a driver built on another speaks that one's protocol
# (and changes when it does); `engine` — it carries the embedded engine
# too, of the release it is built with.  `follows` False — built on another
# by a range of its versions, so it need not change when that one does.
DRIVERS = [
    {"name": "rust", "label": "Rust (`nucleus-client`)", "dir": "crates/client",
     "version": ("Cargo.toml", "workspace"),
     "protocol": ("crates/client/src/lib.rs", r"pub const PROTOCOL_VERSION: u16 = (\d+);")},
    {"name": "python", "label": "Python", "dir": "drivers/python", "engine": True,
     "version": ("drivers/python/pyproject.toml", r'(?m)^version = "([^"]+)"'),
     "protocol": ("drivers/python/nucleus/__init__.py", r"(?m)^PROTOCOL_VERSION = (\d+)")},
    {"name": "django", "label": "Django backend", "dir": "drivers/django", "uses": "python",
     "version": ("drivers/django/pyproject.toml", r'(?m)^version = "([^"]+)"')},
    {"name": "js", "label": "JavaScript / TypeScript", "dir": "drivers/js", "engine": True,
     "version": ("drivers/js/package.json", r'"version": "([^"]+)"'),
     "protocol": ("drivers/js/src/core.ts", r"export const PROTOCOL_VERSION = (\d+);")},
    {"name": "java", "label": "Java", "dir": "drivers/java",
     "version": ("drivers/java/pom.xml", r"<artifactId>nucleus-client</artifactId>\s*<version>([^<]+)</version>"),
     "protocol": ("drivers/java/src/main/java/org/nucleusdb/NucleusClient.java",
                  r"public static final int PROTOCOL_VERSION = (\d+);")},
    {"name": "hibernate", "label": "Hibernate dialect", "dir": "drivers/hibernate", "uses": "java",
     "version": ("drivers/hibernate/pom.xml", r"<artifactId>nucleus-hibernate</artifactId>\s*<version>([^<]+)</version>")},
    {"name": "android", "label": "Android", "dir": "drivers/android", "uses": "java", "engine": True,
     "version": ("drivers/android/gradle.properties", r"(?m)^version=(\S+)")},
    {"name": "c", "label": "C", "dir": "drivers/c",
     "version": ("drivers/c/nucleus.h", r'#define NC_VERSION "([^"]+)"'),
     "protocol": ("drivers/c/nucleus.h", r"#define NC_PROTOCOL_VERSION (\d+)")},
    {"name": "cpp", "label": "C++", "dir": "drivers/cpp", "uses": "c",
     "version": ("drivers/cpp/nucleus.hpp", r'#define NUCLEUS_HPP_VERSION "([^"]+)"')},
    {"name": "swift", "label": "Swift", "dir": "drivers/swift", "uses": "c", "engine": True,
     "version": ("drivers/swift/Sources/Nucleus/Connection.swift", r'public let version = "([^"]+)"')},
    {"name": "dart", "label": "Dart / Flutter", "dir": "drivers/dart",
     "version": ("drivers/dart/pubspec.yaml", r"(?m)^version: (\S+)"),
     "protocol": ("drivers/dart/lib/src/client.dart", r"(?m)^const protocolVersion = (\d+);")},
    {"name": "dart_graphql", "label": "Dart: the `graphql` package's cache", "dir": "drivers/dart_graphql",
     "uses": "dart", "follows": False,
     "version": ("drivers/dart_graphql/pubspec.yaml", r"(?m)^version: (\S+)")},
    {"name": "dotnet", "label": ".NET", "dir": "drivers/dotnet",
     "version": ("drivers/dotnet/src/Nucleus.Data/Nucleus.Data.csproj", r"<Version>([^<]+)</Version>"),
     "protocol": ("drivers/dotnet/src/Nucleus.Data/Session.cs", r"ProtocolVersion = (\d+);")},
    {"name": "go", "label": "Go", "dir": "drivers/go",
     "version": ("drivers/go/nucleus.go", r'Version\s*=\s*"([^"]+)"'),
     "protocol": ("drivers/go/nucleus.go", r"ProtocolVersion\s*=\s*(\d+)")},
]

LEVELS = ["none", "patch", "minor", "major"]


# --- reading the tree or a tag ---------------------------------------------

def git(*args, check=True):
    r = subprocess.run(["git", "-C", ROOT, *args], capture_output=True, text=True)
    if check and r.returncode != 0:
        sys.exit(f"git {' '.join(args)}: {r.stderr.strip()}")
    return r


def read(ref, path):
    """A file's text in the tree (ref None) or at a ref; None if missing."""
    if ref is None:
        try:
            with open(os.path.join(ROOT, path), encoding="utf-8") as f:
                return f.read()
        except FileNotFoundError:
            return None
    r = git("show", f"{ref}:{path}", check=False)
    return r.stdout if r.returncode == 0 else None


def find(text, pattern, cast=str):
    m = re.search(pattern, text or "")
    return cast(m.group(1)) if m else None


def subdirs(ref, path):
    if ref is None:
        d = os.path.join(ROOT, path)
        return sorted(n for n in os.listdir(d) if os.path.isdir(os.path.join(d, n)))
    out = git("ls-tree", "--name-only", f"{ref}:{path}", check=False).stdout
    return sorted(n for n in out.split() if read(ref, f"{path}/{n}/Cargo.toml") is not None)


# Each format a database file, its WAL or a node-to-node message is kept
# in, and the constant(s) its version is read from (the newest, where a
# format has a constant per version) — PLAN.md D15.  `disk`: in a database
# (a newer one is refused, naming both); `wire`: between a cluster's
# nodes.  The protocol and the store's pager are the server's own fields.
FORMATS = [
    ("WAL batches", "disk", "crates/storage/src/store.rs", r"BATCH_VERSION\w*"),
    ("encrypted store", "disk", "crates/storage/src/pager.rs", r"ENCRYPTED_FORMAT_VERSION"),
    ("key wrapping", "disk", "crates/crypto/src/keys.rs", r"WRAP_VERSION"),
    ("catalog keyspace", "disk", "crates/sql/src/catalog.rs", r"KEYSPACE_VERSION"),
    ("key encoding", "disk", "crates/sql/src/catalog.rs", r"KEY_ENCODING_VERSION"),
    ("tables", "disk", "crates/sql/src/catalog.rs", r"TABLE_VERSION|TIMED_VERSION"),
    ("orderings", "disk", "crates/sql/src/catalog.rs", r"ORDERING_VERSION"),
    ("rows", "disk", "crates/sql/src/encoding.rs", r"ROW_VERSION"),
    ("schemas", "disk", "crates/sql/src/schemas.rs", r"VERSION"),
    ("views", "disk", "crates/sql/src/views.rs", r"VIEW_VERSION"),
    ("enums", "disk", "crates/sql/src/enums.rs", r"VERSION"),
    ("domains", "disk", "crates/sql/src/usertypes.rs", r"VERSION"),
    ("composite types", "disk", "crates/sql/src/composites.rs", r"VERSION"),
    ("routines", "disk", "crates/sql/src/routines.rs", r"ROUTINE_VERSION"),
    ("triggers", "disk", "crates/sql/src/triggers.rs", r"TRIGGER_VERSION"),
    ("event triggers", "disk", "crates/sql/src/triggers/events.rs", r"EVENT_TRIGGER_VERSION"),
    ("schedules", "disk", "crates/sql/src/schedules.rs", r"SCHEDULE_\w*VERSION"),
    ("roles", "disk", "crates/sql/src/roles.rs", r"VERSION"),
    ("databases", "disk", "crates/sql/src/databases.rs", r"VERSION"),
    ("transactions prepared", "disk", "crates/txn/src/engine.rs", r"VERSION"),
    ("commits in several databases", "disk", "crates/sql/src/together.rs", r"VERSION"),
    ("role settings", "disk", "crates/sql/src/role_settings.rs", r"VERSION"),
    ("privileges", "disk", "crates/sql/src/privileges.rs", r"VERSION"),
    ("policies", "disk", "crates/sql/src/policies.rs", r"VERSION"),
    ("rules", "disk", "crates/sql/src/rules.rs", r"VERSION"),
    ("tokens", "disk", "crates/sql/src/tokens.rs", r"VERSION"),
    ("secrets", "disk", "crates/sql/src/secrets.rs", r"VERSION"),
    ("sequences", "disk", "crates/sql/src/sequences.rs", r"VERSION"),
    ("migrations", "disk", "crates/sql/src/migrations.rs", r"VERSION"),
    ("models", "disk", "crates/sql/src/models.rs", r"VERSION"),
    ("foreign servers and tables", "disk", "crates/sql/src/foreign.rs", r"VERSION"),
    ("embedding jobs", "disk", "crates/sql/src/embedding.rs", r"ENTRY_VERSION"),
    ("erasure records", "disk", "crates/sql/src/forget.rs", r"RECORD_VERSION"),
    ("statistics", "disk", "crates/sql/src/stats.rs", r"STATS_VERSION"),
    ("statistics' sample", "disk", "crates/sql/src/stats.rs", r"KEPT_VERSION"),
    ("sealed values", "disk", "crates/sql/src/sealed.rs", r"VERSION"),
    ("HyperLogLog sketches", "disk", "crates/sql/src/hll.rs", r"VERSION"),
    ("DDSketch sketches", "disk", "crates/sql/src/ddsketch.rs", r"VERSION"),
    ("vector index (HNSW)", "disk", "crates/sql/src/hnsw/store.rs", r"ROOT_VERSION"),
    ("text index", "disk", "crates/sql/src/text/index/store.rs", r"ROOT_VERSION"),
    ("text index segments", "disk", "crates/sql/src/text/index/segment.rs", r"VERSION"),
    ("range descriptors", "disk", "crates/range/src/desc.rs", r"VERSION"),
    ("range state", "disk", "crates/raft/src/range.rs", r"STATE_VERSION"),
    ("cluster record", "disk", "crates/raft/src/driver.rs", r"CLUSTER_RECORD_VERSION"),
    ("cluster node records", "disk", "crates/raft/src/driver.rs", r"NODE_RECORD_VERSION"),
    ("PKCS #11 key blobs", "disk", "modules/pkcs11/src/lib.rs", r"BLOB_VERSION"),
    ("query fragments", "wire", "crates/sql/src/fragment.rs", r"VERSION|AGGREGATING"),
    ("the bridge to ODBC drivers", "wire", "modules/odbc-fdw/src/wire.rs", r"VERSION"),
]
# Version constants that are no format's (`check` fails on one in neither
# list, so a new format is not left out).
NOT_FORMATS = {
    ("crates/wire/src/lib.rs", "VERSION"): "the protocol (the server's field)",
    ("crates/wire/src/lib.rs", "MIN_VERSION"): "the protocol (the server's field)",
    ("crates/storage/src/pager.rs", "FORMAT_VERSION"): "the store (the server's field)",
    ("crates/storage/src/pager.rs", "OLDEST_FORMAT_VERSION"): "the store (the server's field)",
    ("crates/storage/src/pager.rs", "OLD_ENCRYPTED_FORMAT_VERSION"): "an older encrypted store, still read",
    ("crates/sql/src/ext.rs", "API_VERSION"): "the extension API (the server's field)",
    ("crates/server/src/native.rs", "VERSION"): "the wire crate's, re-exported",
    ("crates/server/src/native.rs", "MIN_VERSION"): "the wire crate's, re-exported",
    ("crates/server/src/replication.rs", "ROUTES_VERSION"): "the protocol version a message needs",
    ("crates/server/src/replication.rs", "BRANCHES_VERSION"): "the protocol version a message needs",
    ("crates/server/src/replication.rs", "CHILDREN_VERSION"): "the protocol version a message needs",
    ("crates/client/src/lib.rs", "PROTOCOL_VERSION"): "the Rust driver's protocol",
    ("crates/raft/src/mvcc.rs", "VERSION"): "a key's tag (a row's version), not a format",
    ("editions/nucleus/build.rs", "RT_VERSION"): "a Windows resource type (the programs' version details), not a format",
}
CONST = re.compile(r"(?m)^\s*(?:pub(?:\([a-z]+\))? )?const ([A-Z][A-Z0-9_]*): u(?:8|16|32|64) = (0x[0-9A-Fa-f]+|\d+);")


def constants(text):
    return {m.group(1): int(m.group(2), 0) for m in CONST.finditer(text or "")}


def formats(ref):
    found = {}
    for name, kind, path, names in FORMATS:
        values = [v for c, v in constants(read(ref, path)).items() if re.fullmatch(names, c)]
        if values:
            found[name] = {"version": max(values), "kind": kind, "file": path}
    return found


def unlisted_constants():
    """Version constants in neither FORMATS nor NOT_FORMATS."""
    out = git("grep", "-l", "-E", r"const [A-Z0-9_]*(VERSION|AGGREGATING)[A-Z0-9_]*: u", "--",
              "crates", "editions", "modules", check=False).stdout.split()
    left = []
    for path in out:
        for c in constants(read(None, path)):
            if "VERSION" not in c:
                continue
            listed = any(p == path and re.fullmatch(n, c) for _, _, p, n in FORMATS)
            if not listed and (path, c) not in NOT_FORMATS:
                left.append(f"{path}: {c}")
    return left


GATE = re.compile(r'Gate\s*\{\s*name:\s*"([^"]+)",\s*level:\s*(\d+),\s*kind:\s*GateKind::(\w+),'
                  r'\s*formats:\s*&\[([^\]]*)\],?\s*\}')


def levels(ref):
    """The levels a build opens and writes, and its gates (PLAN.md §M29 U1;
    crates/storage/src/compat.rs).  None at a tag from before levels."""
    text = read(ref, "crates/storage/src/compat.rs")
    if text is None:
        return None
    c = constants(text)
    # A gate is a constant of its own or stands in its list; a cluster's
    # are those CLUSTER_GATES names (none at a tag from before them).
    gates = [{"name": m[1], "level": int(m[2]), "kind": m[3].lower(),
              "formats": re.findall(r'"([^"]+)"', m[4])}
             for m in GATE.finditer(text.split("#[cfg(test)]", 1)[0])]
    names = {m[2]: m[1] for m in re.finditer(
        r'pub const (\w+): Gate = Gate\s*\{\s*name:\s*"([^"]+)"', text)}
    listed = text.split("pub const CLUSTER_GATES: &[Gate] = &[", 1)
    listed = listed[1].split("];", 1)[0] if len(listed) == 2 else ""
    cluster = [g for g in gates if re.search(rf"\b{names.get(g['name'], '-')}\b", listed)]
    return {"oldest": c.get("OLDEST_LEVEL"), "writes": c.get("LEVEL"),
            "reads": c.get("SEVERAL_DATABASES", c.get("LEVEL")),
            "gates": [g for g in gates if g not in cluster],
            "cluster": c.get("CLUSTER_LEVEL", 1), "cluster_gates": cluster}


def snapshot(ref=None):
    """Every part's version and every format's, in the tree or at a tag."""
    cargo = tomllib.loads(read(ref, "Cargo.toml"))
    version = cargo["workspace"]["package"]["version"]
    wire = read(ref, "crates/wire/src/lib.rs")
    pager = read(ref, "crates/storage/src/pager.rs")
    ext = read(ref, "crates/sql/src/ext.rs")
    server = {
        "version": version,
        "protocol": {"min": find(wire, r"pub const MIN_VERSION: u16 = (\d+);", int),
                     "max": find(wire, r"pub const VERSION: u16 = (\d+);", int)},
        "store": {"oldest": find(pager, r"pub const OLDEST_FORMAT_VERSION: u32 = (\d+);", int),
                  "writes": find(pager, r"pub const FORMAT_VERSION: u32 = (\d+);", int)},
        "extension_api": find(ext, r"pub const API_VERSION: u32 = (\d+);", int),
        "formats": formats(ref),
        "level": levels(ref),
    }
    modules = {}
    for m in subdirs(ref, "modules"):
        t = tomllib.loads(read(ref, f"modules/{m}/Cargo.toml"))
        meta = t["package"].get("metadata", {}).get("nucleus", {})
        modules[m] = {"crate": t["package"]["name"], "version": t["package"]["version"],
                      "extension_api": meta.get("extension-api")}
    drivers = {}
    for d in DRIVERS:
        path, pattern = d["version"]
        v = version if pattern == "workspace" else find(read(ref, path), pattern)
        p = None
        if "protocol" in d:
            p = find(read(ref, d["protocol"][0]), d["protocol"][1], int)
        if v is None and p is None and read(ref, d["dir"] + "/CHANGELOG.md") is None:
            continue  # not there yet at that tag
        drivers[d["name"]] = {"label": d["label"], "version": v, "protocol": p,
                              "uses": d.get("uses"), "engine": d.get("engine", False)}
    for d in drivers.values():
        if d["uses"] and d["uses"] in drivers:
            d["protocol"] = drivers[d["uses"]]["protocol"]
    return {"ref": ref or "tree", "server": server, "modules": modules, "drivers": drivers}


# --- versions -----------------------------------------------------------------

def parse(v):
    m = re.fullmatch(r"(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?", v or "")
    if not m:
        return None
    return (int(m[1]), int(m[2]), int(m[3]), m[4] or "")


def key(v):
    p = parse(v)
    # A pre-release sorts before its release.
    return (p[0], p[1], p[2], p[3] == "", p[3]) if p else (-1,)


def level(old, new):
    """How far a version moved, read as Cargo does: in 0.y.z, y is the
    breaking digit and z the rest."""
    a, b = parse(old), parse(new)
    if a is None or b is None or a == b:
        return "none"
    if a[0] != b[0]:
        return "major"
    if a[0] == 0:
        return "major" if a[1] != b[1] else "minor"
    return "minor" if a[1] != b[1] else "patch"


def negotiated(driver, server):
    """The protocol version a driver and a server agree on (None: none)."""
    p, lo, hi = driver["protocol"], server["protocol"]["min"], server["protocol"]["max"]
    if p is None or hi is None:
        return None
    v = min(p, hi)
    return v if v >= (lo or 1) and v >= DRIVER_OLDEST_PROTOCOL else None


def releases():
    """The release tags, oldest first."""
    tags = git("tag", "-l", "v*").stdout.split()
    return sorted((t for t in tags if parse(t[1:])), key=lambda t: key(t[1:]))


# --- check -------------------------------------------------------------------

def changelog_has(text, version):
    return bool(re.search(rf"(?m)^## (Unreleased|{re.escape(version)})\b", text or ""))


def cmd_check():
    s = snapshot()
    srv, bad = s["server"], []
    for what in ("min", "max"):
        if srv["protocol"][what] is None:
            bad.append(f"the protocol's {what} version not found (crates/wire/src/lib.rs)")
    if None in srv["store"].values():
        bad.append("the store's format versions not found (crates/storage/src/pager.rs)")
    if srv["extension_api"] is None:
        bad.append("the extension API's version not found (crates/sql/src/ext.rs)")
    lv = srv["level"]
    if lv is None or None in (lv["oldest"], lv["writes"]):
        bad.append("the levels not found (crates/storage/src/compat.rs: LEVEL, OLDEST_LEVEL)")
    else:
        known = set(srv["formats"]) | {"protocol", "store"}
        for g, top in ([(g, lv["reads"]) for g in lv["gates"]]
                       + [(g, lv["cluster"]) for g in lv["cluster_gates"]]):
            for f in g["formats"]:
                if f not in known:
                    bad.append(f"gate {g['name']}: no format {f!r} (scripts/compat.py FORMATS)")
            if not 2 <= g["level"] <= top:
                bad.append(f"gate {g['name']}: level {g['level']} outside 2–{top}")
    for c in unlisted_constants():
        bad.append(f"{c}: a version constant neither in FORMATS nor in NOT_FORMATS (scripts/compat.py)")
    if parse(srv["version"]) is None:
        bad.append(f"the server's version {srv['version']!r} is not a semantic version")
    if not changelog_has(read(None, "CHANGELOG.md"), srv["version"]):
        bad.append(f"CHANGELOG.md: no '## Unreleased' or '## {srv['version']}' heading")
    for name, m in s["modules"].items():
        where = f"modules/{name}"
        if parse(m["version"]) is None:
            bad.append(f"{where}: version {m['version']!r} is not a semantic version")
        if m["extension_api"] is None:
            bad.append(f"{where}/Cargo.toml: no [package.metadata.nucleus] extension-api")
        elif m["extension_api"] != srv["extension_api"]:
            bad.append(f"{where}: written for extension API {m['extension_api']}, the server's is "
                       f"{srv['extension_api']} — check the module against the new API, then raise both its "
                       "extension-api and its version")
        if not changelog_has(read(None, f"{where}/CHANGELOG.md"), m["version"]):
            bad.append(f"{where}/CHANGELOG.md: no '## Unreleased' or '## {m['version']}' heading")
    for d in DRIVERS:
        x = s["drivers"].get(d["name"])
        if x is None or x["version"] is None:
            bad.append(f"{d['dir']}: its version not found ({d['version'][0]})")
            continue
        if parse(x["version"]) is None:
            bad.append(f"{d['dir']}: version {x['version']!r} is not a semantic version")
        if x["protocol"] is None:
            bad.append(f"{d['dir']}: the protocol version it speaks not found")
        elif x["protocol"] > srv["protocol"]["max"]:
            bad.append(f"{d['dir']}: speaks protocol {x['protocol']}, newer than the server's "
                       f"{srv['protocol']['max']}")
        elif negotiated(x, srv) is None:
            bad.append(f"{d['dir']}: protocol {x['protocol']} is older than the server's oldest, "
                       f"{srv['protocol']['min']}")
        log = "CHANGELOG.md" if d["name"] == "rust" else f"{d['dir']}/CHANGELOG.md"
        if d["name"] != "rust" and not changelog_has(read(None, log), x["version"]):
            bad.append(f"{log}: no '## Unreleased' or '## {x['version']}' heading")
    if bad:
        print("compat: " + "\n compat: ".join(bad), file=sys.stderr)
        return 1
    print(f"compat: server {srv['version']} (protocol {srv['protocol']['min']}–{srv['protocol']['max']}, "
          f"store {srv['store']['oldest']}–{srv['store']['writes']}, extension API {srv['extension_api']}), "
          f"{len(s['modules'])} modules, {len(s['drivers'])} drivers agree")
    return 0


# --- docs --------------------------------------------------------------------

RULES = """\
## How the versions move

Semantic versioning (semver.org), read as Cargo reads 0.y.z: before 1.0,
y is the breaking digit and z the rest.  `scripts/compat.py release`
checks each before a release tag is built, against the release before it:

- **The server** (with the CLI, the Rust crates and the embedded library:
  one version, `Cargo.toml`) — breaking (major) when it stops speaking a
  protocol version (`MIN_VERSION` raised: older drivers refused), stops
  reading a store format (`OLDEST_FORMAT_VERSION` raised: older databases
  need a dump) or changes the extension API (`API_VERSION`: modules must
  follow); a minor at least when it speaks a new protocol version or
  writes a new store or record format (a database it has written is not
  opened by an older release — no downgrade); a patch otherwise.
- **A module** — its own version, raised when its directory changed;
  breaking when it moves to another extension API (it no longer builds
  with an older server).
- **A driver** — its own version, raised when it (or the driver it is
  built on, unless it takes a range of that one's versions) changed; a
  minor at least when it speaks a new protocol version.  A driver reads
  every protocol version from 1 on, so it works with every server release
  that still speaks one it does.
- **Each changelog** names the version: the entries under `## Unreleased`
  move under `## <version>` before the tag.
"""


def table(head, rows):
    out = ["| " + " | ".join(head) + " |", "|" + "|".join("---" for _ in head) + "|"]
    out += ["| " + " | ".join(str(c) for c in r) + " |" for r in rows]
    return "\n".join(out)


def docs_text():
    s = snapshot()
    srv = s["server"]
    p, st = srv["protocol"], srv["store"]
    out = [
        "<!-- Generated by scripts/compat.py docs from the manifests and the code's",
        "     version constants; CI checks it is current.  Do not edit by hand. -->",
        "",
        "# Compatibility",
        "",
        "Which versions of nucleus's parts work together, in this tree (PLAN.md",
        "§M28 D1).  Each release carries the same for every release so far:",
        "`compatibility.md` and `compatibility.json` among its files, with the",
        "drivers of each release tested against the oldest and the newest server",
        "they claim (CI).",
        "",
        f"## The server — {srv['version']}",
        "",
        table(["", "version"], [
            ["The server, the CLI (`nucleus`, `ncsql`), the Rust crates, the embedded library",
             srv["version"]],
            ["The client protocol (ncp; `crates/wire`)", f"speaks {p['min']}–{p['max']}"],
            ["The store (pager and WAL; `crates/storage`)",
             f"reads formats {st['oldest']}–{st['writes']}, writes {st['writes']}"],
            ["The extension API (modules; `nucleus_sql::ext`)", srv["extension_api"]],
            ["A database's level (`crates/storage/src/compat.rs`; PLAN.md §M29)",
             f"opens {srv['level']['oldest']}–{srv['level'].get('reads', srv['level']['writes'])}, a new one at {srv['level']['writes']}"],
            ["A cluster's level (the same file; what its nodes alone write)",
             f"reads up to {srv['level']['cluster']}, a new one at {srv['level']['cluster']}"],
        ]),
        "",
        "A database keeps its level: the newest formats it may be written in.  Each",
        "new version of a format, a Raft command or a message between nodes is",
        "behind a gate, written only once the level reaches it — raised by",
        "finalization, or, for a gate above the level of a new database, when",
        "what it guards is first made (from 0.5.0: a view, schema, domain,",
        "composite type, function, trigger or schedule, a deferrable or unvalidated",
        "foreign key, a role's setting, a token held to databases, a second",
        "database); until then the release before still opens the database:",
        "",
        (table(["gate", "level", "kind", "formats"],
               [[f"`{g['name']}`", g["level"], g["kind"], ", ".join(g["formats"])]
                for g in srv["level"]["gates"]])
         if srv["level"]["gates"] else "No gate yet: level 1 is the first release's formats."),
        "",
        "A cluster has a level of its own, raised once every node runs a release",
        "that reads it; its nodes' databases stay at theirs:",
        "",
        table(["gate", "level", "kind", "formats"],
              [[f"`{g['name']}`", g["level"], g["kind"], ", ".join(g["formats"])]
               for g in srv["level"]["cluster_gates"]]),
        "",
        "Each format a database or its WAL keeps (`disk`) or a cluster's nodes",
        "send one another (`wire`) carries its own version; a newer one is",
        "refused, naming both, and older ones still read:",
        "",
        table(["format", "kept", "version", "file"],
              [[n, r["kind"], r["version"], f"`{r['file']}`"] for n, r in srv["formats"].items()]),
        "",
        "## Modules",
        "",
        "Built into the server (`modules/`); each with its own version and the",
        "extension API it is written for.",
        "",
        table(["module", "version", "extension API", "with this server"],
              [[f"`{n}`", m["version"], m["extension_api"],
                "yes" if m["extension_api"] == srv["extension_api"] else "no"]
               for n, m in s["modules"].items()]),
        "",
        "## Drivers",
        "",
        "Each with its own version, speaking a protocol version of its own; with",
        "a server they agree on the lower of theirs.",
        "",
        table(["driver", "version", "speaks protocol", "with this server", "embedded engine"],
              [[d["label"], d["version"], d["protocol"],
                f"protocol {negotiated(d, srv)}" if negotiated(d, srv) else "no",
                f"this release's (store {st['oldest']}–{st['writes']})" if d["engine"] else "—"]
               for d in s["drivers"].values()]),
        "",
        RULES,
    ]
    return "\n".join(out)


def cmd_docs(args):
    if args and args[0] == "--check":
        want, have = docs_text(), read(None, os.path.relpath(os.path.abspath(args[1]), ROOT))
        if have != want:
            print(f"compat: {args[1]} is not current — run scripts/compat.py docs {args[1]}",
                  file=sys.stderr)
            return 1
        print(f"compat: {args[1]} is current")
        return 0
    with open(args[0], "w", encoding="utf-8") as f:
        f.write(docs_text())
    return 0


# --- every release -------------------------------------------------------------

def cmd_matrix(md, js):
    snaps = [snapshot(t) for t in releases()]
    tree = snapshot()
    if not snaps or snaps[-1]["server"]["version"] != tree["server"]["version"]:
        snaps.append(tree)
    servers = [x["server"]["version"] for x in snaps]
    order = {d["name"]: i for i, d in enumerate(DRIVERS)}
    found = {}
    for x in snaps:
        for name, d in x["drivers"].items():
            if d["version"] is not None:
                found.setdefault((name, d["version"], d["protocol"]), d)
    rows = [[d["label"], d["version"], d["protocol"]]
            + [negotiated(d, y["server"]) or "—" for y in snaps]
            for (_, _, _), d in sorted(found.items(), key=lambda kv: (order[kv[0][0]], key(kv[0][1])))]
    out = [
        "# nucleus — compatibility of every release",
        "",
        "Generated by `scripts/compat.py matrix`.  A cell: the protocol version",
        "a driver and a server agree on (— none).",
        "",
        "## Servers",
        "",
        table(["server", "protocol", "store reads", "store writes", "extension API", "level"],
              [[x["server"]["version"],
                f"{x['server']['protocol']['min']}–{x['server']['protocol']['max']}",
                f"{x['server']['store']['oldest']}–{x['server']['store']['writes']}",
                x["server"]["store"]["writes"], x["server"]["extension_api"],
                (x["server"].get("level") or {}).get("writes", "—")] for x in snaps]),
        "",
        "## Drivers × servers",
        "",
        table(["driver", "version", "speaks"] + servers, rows),
        "",
        "## Modules in each server",
        "",
        table(["module"] + servers,
              [[f"`{m}`"] + [f"{x['modules'][m]['version']} (API {x['modules'][m]['extension_api']})"
                             if m in x["modules"] else "—" for x in snaps]
               for m in sorted({m for x in snaps for m in x["modules"]})]),
        "",
    ]
    with open(md, "w", encoding="utf-8") as f:
        f.write("\n".join(out))
    with open(js, "w", encoding="utf-8") as f:
        json.dump({"releases": snaps}, f, indent=2, ensure_ascii=False)
        f.write("\n")
    return 0


def cmd_oldest_server():
    tree = snapshot()
    net = [d for n, d in tree["drivers"].items() if d["protocol"] is not None]
    for t in releases():
        srv = snapshot(t)["server"]
        if all(negotiated(d, srv) for d in net):
            print(t)
            return 0
    return 0


# --- a release -----------------------------------------------------------------

def changed(prev, paths):
    return git("diff", "--quiet", prev, "HEAD", "--", *paths, check=False).returncode != 0


def unreleased_entries(text):
    m = re.search(r"(?ms)^## Unreleased[^\n]*\n(.*?)(?=^## |\Z)", text or "")
    return bool(m and m.group(1).strip())


def need(errors, what, old, new, required):
    got = level(old, new)
    if key(new) < key(old):
        errors.append(f"{what}: {new} is older than the last release's {old}")
    elif LEVELS.index(got) < LEVELS.index(required):
        errors.append(f"{what}: {old} → {new} is a {got} change; it needs a {required} one at least")


def cmd_release(tag):
    tree = snapshot()
    srv = tree["server"]
    errors, notes = [], []
    if tag != f"v{srv['version']}":
        errors.append(f"the tag {tag} is not v{srv['version']} (Cargo.toml)")
    before = [t for t in releases() if key(t[1:]) < key(tag[1:])]
    prev = before[-1] if before else None
    old = snapshot(prev) if prev else None

    logs = {"the server": ("CHANGELOG.md", srv["version"])}
    for n, m in tree["modules"].items():
        logs[f"module {n}"] = (f"modules/{n}/CHANGELOG.md", m["version"])
    for d in DRIVERS:
        if d["name"] in tree["drivers"] and d["name"] != "rust":
            logs[f"driver {d['name']}"] = (f"{d['dir']}/CHANGELOG.md", tree["drivers"][d["name"]]["version"])

    if old is None:
        notes.append(f"The first release.  Server {srv['version']}: protocol "
                     f"{srv['protocol']['min']}–{srv['protocol']['max']}, store format "
                     f"{srv['store']['writes']} (reads {srv['store']['oldest']} on), extension API "
                     f"{srv['extension_api']}.")
        must = list(logs)
    else:
        os_, ns = old["server"], srv
        req, why = "patch", []

        def raise_(lvl, text):
            nonlocal req
            why.append(text)
            if LEVELS.index(lvl) > LEVELS.index(req):
                req = lvl

        if ns["protocol"]["min"] != os_["protocol"]["min"]:
            raise_("major", f"oldest protocol spoken {os_['protocol']['min']} → {ns['protocol']['min']}")
        if ns["protocol"]["max"] != os_["protocol"]["max"]:
            raise_("minor", f"protocol {os_['protocol']['max']} → {ns['protocol']['max']}")
        if ns["store"]["oldest"] != os_["store"]["oldest"]:
            raise_("major", f"oldest store format read {os_['store']['oldest']} → {ns['store']['oldest']}"
                            " (older databases need a dump and a reload)")
        if ns["store"]["writes"] != os_["store"]["writes"]:
            raise_("minor", f"store format {os_['store']['writes']} → {ns['store']['writes']}"
                            " (no downgrade: an older release does not open it)")
        ol, nl = os_.get("level"), ns.get("level")
        if ol and nl:
            if nl["oldest"] != ol["oldest"]:
                raise_("major", f"oldest level opened {ol['oldest']} → {nl['oldest']}"
                                " (older databases need an older release's upgrade first)")
            if nl["writes"] != ol["writes"]:
                raise_("minor", f"level {ol['writes']} → {nl['writes']}: "
                       + ", ".join(g["name"] for g in nl["gates"] if g["level"] > ol["writes"]))
            if nl.get("cluster", 1) != ol.get("cluster", 1):
                raise_("minor", f"cluster level {ol.get('cluster', 1)} → {nl['cluster']}: "
                       + ", ".join(g["name"] for g in nl["cluster_gates"]
                                   if g["level"] > ol.get("cluster", 1)))
        if ns["extension_api"] != os_["extension_api"]:
            raise_("major", f"extension API {os_['extension_api']} → {ns['extension_api']}")
        for r in sorted(set(ns["formats"]) | set(os_.get("formats", {}))):
            a = os_.get("formats", {}).get(r, {}).get("version")
            b = ns["formats"].get(r, {}).get("version")
            if a != b and a is not None and ol and nl:
                gated = (any(r in g["formats"] and g["level"] > ol["writes"] for g in nl["gates"])
                         or any(r in g["formats"] and g["level"] > ol.get("cluster", 1)
                                for g in nl.get("cluster_gates", [])))
                if not gated:
                    errors.append(f"the {r} format {a} → {b} has no gate above level {ol['writes']} "
                                  "(crates/storage/src/compat.rs GATES): an older build of this "
                                  "level would meet it")
            if a != b:
                kind = ns["formats"].get(r, os_.get("formats", {}).get(r, {})).get("kind")
                gate = next((g for g in (nl or {}).get("gates", []) if r in g["formats"]
                             and g["level"] > (ol or {}).get("writes", 0)), None)
                if gate:
                    when = ("after finalization" if gate["level"] <= nl["writes"]
                            else "raised to when it is first needed")
                    after = f" (gate `{gate['name']}`: written from level {gate['level']}, {when})"
                elif kind == "disk":
                    after = " (no downgrade: an older release does not read it)"
                else:
                    after = " (a cluster's nodes upgraded together, or the newest held back)"
                raise_("minor", f"{r} format {a or 'new'} → {b or 'gone'}{after}")
        need(errors, "the server", os_["version"], ns["version"], req)
        notes.append(f"Server {os_['version']} → {ns['version']}.")
        notes += [f"- {w}" for w in why] or ["- no format or protocol changed"]
        must = ["the server"]

        mod_notes = []
        for n, m in tree["modules"].items():
            o = old["modules"].get(n)
            if o is None:
                mod_notes.append(f"- `{n}` {m['version']} (new)")
                must.append(f"module {n}")
            elif changed(prev, [f"modules/{n}"]) or o["version"] != m["version"]:
                moved = None not in (o["extension_api"], m["extension_api"]) \
                    and o["extension_api"] != m["extension_api"]
                r = "major" if moved else "patch"
                need(errors, f"module {n}", o["version"], m["version"], r)
                mod_notes.append(f"- `{n}` {o['version']} → {m['version']}")
                must.append(f"module {n}")
        if mod_notes:
            notes += ["", "Modules:"] + mod_notes

        drv_notes = []
        for d in DRIVERS:
            n = d["name"]
            x, o = tree["drivers"].get(n), old["drivers"].get(n)
            if x is None or n == "rust":
                continue
            if o is None or o["version"] is None:
                drv_notes.append(f"- {x['label']} {x['version']} (new; protocol {x['protocol']})")
                must.append(f"driver {n}")
                continue
            dirs = [d["dir"]] + ([next(e["dir"] for e in DRIVERS if e["name"] == d["uses"])]
                                 if d.get("uses") and d.get("follows", True) else [])
            if changed(prev, dirs) or o["version"] != x["version"]:
                r = "minor" if o["protocol"] != x["protocol"] else "patch"
                need(errors, f"driver {n}", o["version"], x["version"], r)
                p = f" (protocol {o['protocol']} → {x['protocol']})" if o["protocol"] != x["protocol"] else ""
                drv_notes.append(f"- {x['label']} {o['version']} → {x['version']}{p}")
                must.append(f"driver {n}")
        if drv_notes:
            notes += ["", "Drivers:"] + drv_notes

    for what in must:
        path, version = logs[what]
        text = read(None, path)
        if not re.search(rf"(?m)^## {re.escape(version)}\b", text or ""):
            errors.append(f"{path}: no '## {version}' heading ({what})")
        if unreleased_entries(text):
            errors.append(f"{path}: entries left under '## Unreleased' — move them under '## {version}'")

    if errors:
        print("compat: " + "\n compat: ".join(errors), file=sys.stderr)
        return 1
    print("## Versions and formats\n")
    print("\n".join(notes))
    print("\nWhich drivers and modules work with which server: `compatibility.md`.")
    print("\n## Upgrading\n")
    print("\n".join(upgrade_notes(old, tree, prev)))
    return 0


def one_way(level, prev):
    """What `prev` opens of what a build at `level` writes."""
    top = level.get("reads", level.get("writes", 1))
    if top == level.get("writes", 1):
        return f"{prev} still opens what this release writes."
    return (f"{prev} still opens a database until something it does not know is first made there "
            f"(compatibility.md lists it): that raises the database to level {top}, and {prev} "
            "refuses it from then on.  Make a backup first if you may want to go back.")


def upgrade_notes(old, tree, prev):
    """The release notes' upgrade part (PLAN.md §M29 U7): what the
    release does to a database and to a deployment, from the levels."""
    nl = tree["server"].get("level") or {}
    out = []
    if old is None:
        out.append(f"The first release: databases are made at level {nl.get('writes', 1)}.")
    else:
        ol = old["server"].get("level") or {"writes": 1, "oldest": 1}
        if nl.get("writes", 1) > ol["writes"]:
            gates = ", ".join(f"`{g['name']}`" for g in nl.get("gates", []) if g["level"] > ol["writes"])
            out.append(f"This release raises a database's level from {ol['writes']} to {nl['writes']}"
                       + (f" ({gates})" if gates else "") + ".  At its first open each database is "
                       "backed up beside itself, then finalized; until it is (`--upgrade hold`), "
                       f"{prev} still opens it, and after it the way back is the backup.")
            out.append("")
            out.append("- Replicas first, then the primary: a primary holds its level while a "
                       "replica does not read it.")
            out.append("- A cluster node by node: its level is raised once every node runs this "
                       "release; meanwhile ranges are not reshaped and schema changes wait.")
        elif nl.get("cluster", 1) > ol.get("cluster", 1):
            # A cluster's level is apart from its nodes' databases'.
            gates = ", ".join(f"`{g['name']}`" for g in nl.get("cluster_gates", [])
                              if g["level"] > ol.get("cluster", 1))
            out.append(f"A single database: nothing to finalize (level {nl.get('writes', 1)}), "
                       "a primary and its replicas upgraded one by one, replicas first; "
                       + one_way(nl, prev))
            out.append("")
            out.append(f"**A cluster**: its level rises from {ol.get('cluster', 1)} to {nl['cluster']}"
                       + (f" ({gates})" if gates else "") + ".  Upgrade it node by node; schema "
                       "changes are refused meanwhile.  Once every node runs this release the "
                       f"level is raised on its own, and from then on {prev} no longer starts in "
                       "the cluster.  To keep the way back open, start one node with "
                       "`--upgrade hold`.")
        else:
            out.append(f"Nothing to finalize (level {nl.get('writes', 1)}); replicas and "
                       "clusters are upgraded node by node, replicas first; "
                       + one_way(nl, prev))
        if nl.get("oldest", 1) > ol.get("oldest", 1):
            out.append("")
            out.append(f"Databases below level {nl['oldest']} are not opened: upgrade them with "
                       "an earlier release first.")
    out.append("")
    out.append("How, for an embedded database, one server, replicas and a cluster: "
               "`docs/upgrading.md`.")
    return out


def main():
    a = sys.argv[1:]
    if not a:
        sys.exit(__doc__)
    if a[0] == "json":
        print(json.dumps(snapshot(a[1] if len(a) > 1 else None), indent=2, ensure_ascii=False))
        return 0
    if a[0] == "docs" and len(a) >= 2:
        return cmd_docs(a[1:])
    if a[0] == "check":
        return cmd_check()
    if a[0] == "matrix" and len(a) == 3:
        return cmd_matrix(a[1], a[2])
    if a[0] == "release" and len(a) == 2:
        return cmd_release(a[1])
    if a[0] == "oldest-server":
        return cmd_oldest_server()
    sys.exit(__doc__)


if __name__ == "__main__":
    sys.exit(main())
