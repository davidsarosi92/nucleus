#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

"""The language registries' packages of a release (PLAN.md §M28 D3), and
whether each is published already.  Standard library only.

    scripts/registries.py versions                      each package's name and version
    scripts/registries.py published <registry> <name> <version>
                                                        exit 0 if there, 1 if not
    scripts/registries.py held <registry> <name> <version>
                                                        exit 0 (and why) if HELD keeps
                                                        it back until a day not yet come
    scripts/registries.py wheels <engines dir> <out>    the Python wheels, one per
                                                        platform's engine, and the
                                                        pure one
    scripts/registries.py maven-bundle <out.zip> <artifact> <pom> <file>…
                                                        a Central Portal bundle: the
                                                        files with their .asc, .md5,
                                                        .sha1 in Maven's layout
    scripts/registries.py maven-upload <bundle.zip>     to the Central Portal
                                                        (MAVEN_CENTRAL_USERNAME,
                                                        MAVEN_CENTRAL_PASSWORD: a
                                                        portal token)
    scripts/registries.py npm-native <nucleus.node> <platform-arch> <out dir>
                                                        the embedded edition's addon as
                                                        npm package nucleus-db-<platform-arch>
    scripts/registries.py npm-optional <package.json> <platform-arch>…
                                                        the driver's package naming those
                                                        as its optional dependencies
    scripts/registries.py android-files <aar> <out dir> the AAR's pom, sources and
                                                        javadoc jars, named for Maven
    scripts/registries.py swift-package <Package.swift> <xcframework.zip> <url>
                                                        the Swift package's manifest for
                                                        its tag: the engine a binary
                                                        target at <url>, by its checksum

A registry is crates, npm, pypi, maven (`group:artifact`) or pub.  Each
publishing step of release.yml asks `published` first, so a release
whose driver kept its version publishes nothing for it, and a step run
again publishes nothing twice.  Signing: `maven-bundle` signs with gpg
(NUCLEUS_GPG_KEY, NUCLEUS_GPG_PASSPHRASE_FILE), as release.yml signs the
sums.
"""

import base64
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "scripts"))
import compat  # noqa: E402

GROUP = "org.nucleusdb"

# Versions kept back from their registry until a day (UTC), though the
# tree has them (the first release from then on publishes the tree's).
HELD = {}
# Whole registries kept back so.  Maven Central takes about seven
# releases of an organization a month: December 2026 went over it (the
# Java driver's 0.2.x, the Android library, the Hibernate dialect, the
# Spring Boot starter), and its grace period ends on 2027-01-21 — every
# Maven artifact waits for that day, and the newest of each then goes
# out, one release apiece (the owner's call, 2026-12-23).
HELD_REGISTRIES = {"maven": "2027-01-21"}


def held(registry, name, version, today=None):
    """The day ``name`` ``version`` is kept back until, if that day has
    not come; else None."""
    import datetime

    until = HELD.get((registry, name, version)) or HELD_REGISTRIES.get(registry)
    today = today or datetime.datetime.now(datetime.timezone.utc).date().isoformat()
    return until if until is not None and today < until else None
# The crates published (MIT: the client and what it needs), in order:
# at the server's version, and the modules at their own.
CRATES = ["nucleus-crypto", "nucleus-wire", "nucleus-client"]
MODULE_CRATES = {"nucleus-tls-client": "modules/tls-client/Cargo.toml"}
# The engines a wheel is made of (scripts/dart-engines.sh's names).
WHEEL_ENGINES = ["linux-x64", "linux-arm64", "macos-arm64", "macos-x64", "windows-x64"]
AGENT = "nucleus-release (https://github.com/davidsarosi92/nucleus)"


def driver_version(name):
    d = next(d for d in compat.DRIVERS if d["name"] == name)
    path, pattern = d["version"]
    if pattern == "workspace":
        return server_version()
    return compat.find(compat.read(None, path), pattern)


def server_version():
    return compat.find(compat.read(None, "Cargo.toml"), r'(?m)^version = "([^"]+)"')


def versions():
    """(registry, name, version) of everything a release may publish."""
    v = server_version()
    out = [("crates", c, v) for c in CRATES]
    out += [
        ("crates", c, compat.find(compat.read(None, path), r'(?m)^version = "([^"]+)"'))
        for c, path in MODULE_CRATES.items()
    ]
    out += [
        ("npm", "nucleus-db", driver_version("js")),
        ("pypi", "nucleus-db", driver_version("python")),
        ("pypi", "django-nucleus-db", driver_version("django")),
        ("maven", f"{GROUP}:nucleus-client", driver_version("java")),
        ("maven", f"{GROUP}:nucleus-hibernate", driver_version("hibernate")),
        ("maven", f"{GROUP}:nucleus-android", driver_version("android")),
        ("pub", "nucleus_db", driver_version("dart")),
        ("pub", "nucleus_graphql", driver_version("dart_graphql")),
        ("swift", "nucleus-swift", driver_version("swift")),
        ("go", "nucleus-go", driver_version("go")),
        ("nuget", "NucleusDB.Data", driver_version("dotnet")),
    ]
    return out


def status(url):
    req = urllib.request.Request(url, headers={"User-Agent": AGENT})
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            return r.status
    except urllib.error.HTTPError as e:
        return e.code
    except (urllib.error.URLError, OSError) as e:
        sys.exit(f"registries.py: {url}: {e}")


def published(registry, name, version):
    if registry == "crates":
        url = f"https://crates.io/api/v1/crates/{name}/{version}"
    elif registry == "npm":
        url = f"https://registry.npmjs.org/{name}/{version}"
    elif registry == "pypi":
        url = f"https://pypi.org/pypi/{name}/{version}/json"
    elif registry == "maven":
        group, artifact = name.split(":")
        url = f"https://repo1.maven.org/maven2/{group.replace('.', '/')}/{artifact}/{version}/{artifact}-{version}.pom"
    elif registry == "pub":
        url = f"https://pub.dev/api/packages/{name}/versions/{version}"
    elif registry == "nuget":
        i = name.lower()
        url = f"https://api.nuget.org/v3-flatcontainer/{i}/{version}/{i}.nuspec"
    else:
        sys.exit(f"registries.py: no registry {registry}")
    s = status(url)
    if s == 200:
        return True
    if s == 404:
        return False
    sys.exit(f"registries.py: {url}: HTTP {s} — neither there nor not")


def wheels(engines, out):
    """A wheel per platform's engine, and the pure-Python one (a server's
    driver, for every other platform)."""
    made = 0
    for t in WHEEL_ENGINES:
        libs = [f for f in sorted(os.listdir(engines)) if re.fullmatch(rf"nucleus_embedded-[^-]+-{t}\.(so|dylib|dll)", f)]
        if not libs:
            sys.exit(f"registries.py: no {t} engine in {engines}")
        subprocess.run([sys.executable, os.path.join(ROOT, "drivers/python/build_wheel.py"),
                        os.path.join(engines, libs[-1]), "--out", out], check=True, timeout=900)
        made += 1
    # The pure one from a copy: setuptools builds in the tree it is given.
    with tempfile.TemporaryDirectory() as tmp:
        src = os.path.join(tmp, "python")
        shutil.copytree(os.path.join(ROOT, "drivers/python"), src,
                        ignore=shutil.ignore_patterns("build", "*.egg-info", "__pycache__", "*.so", "*.dylib", "*.dll"))
        subprocess.run([sys.executable, "-m", "pip", "wheel", "--no-deps", "-w", os.path.abspath(out), src],
                       check=True, timeout=900)
    print(f"{made} platform wheels and the pure one in {out}")


def sign(path):
    """An armoured detached signature of `path` (written beside nothing:
    the bytes are returned)."""
    key = os.environ.get("NUCLEUS_GPG_KEY")
    if not key:
        sys.exit("registries.py: NUCLEUS_GPG_KEY not set (Maven Central wants signatures)")
    cmd = ["gpg", "--batch", "--yes", "--armor", "--detach-sign", "--local-user", key, "-o", "-"]
    if os.environ.get("NUCLEUS_GPG_PASSPHRASE_FILE"):
        cmd[1:1] = ["--pinentry-mode", "loopback", "--passphrase-file", os.environ["NUCLEUS_GPG_PASSPHRASE_FILE"]]
    return subprocess.run(cmd + [path], check=True, timeout=120, capture_output=True).stdout


def maven_bundle(out, artifact, pom, files):
    """`artifact`'s files (`<artifact>-<version>[-<classifier>].<ext>`) and
    its pom, each with its signature and sums, under Maven's layout."""
    text = open(pom, encoding="utf-8").read()
    version = re.search(rf"<artifactId>{re.escape(artifact)}</artifactId>\s*<version>([^<]+)</version>", text)
    if not version:
        sys.exit(f"registries.py: {pom} has no version of {artifact}")
    version = version.group(1)
    base = f"{GROUP.replace('.', '/')}/{artifact}/{version}"
    entries = {f"{artifact}-{version}.pom": pom}
    for f in files:
        name = os.path.basename(f)
        if not name.startswith(f"{artifact}-{version}"):
            sys.exit(f"registries.py: {name} is not {artifact} {version}'s")
        entries[name] = f
    for want in ("-sources.jar", "-javadoc.jar"):
        if not any(n.endswith(want) for n in entries):
            sys.exit(f"registries.py: Maven Central wants {artifact}-{version}{want}")
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
        for name, path in sorted(entries.items()):
            data = open(path, "rb").read()
            z.writestr(f"{base}/{name}", data)
            z.writestr(f"{base}/{name}.asc", sign(path))
            z.writestr(f"{base}/{name}.md5", hashlib.md5(data).hexdigest())
            z.writestr(f"{base}/{name}.sha1", hashlib.sha1(data).hexdigest())
    print(out, sorted(entries))


def maven_upload(bundle):
    user, password = os.environ.get("MAVEN_CENTRAL_USERNAME"), os.environ.get("MAVEN_CENTRAL_PASSWORD")
    if not user or not password:
        sys.exit("registries.py: MAVEN_CENTRAL_USERNAME and MAVEN_CENTRAL_PASSWORD (a portal token) not set")
    token = base64.b64encode(f"{user}:{password}".encode()).decode()
    boundary = "nucleus-" + hashlib.sha256(os.urandom(16)).hexdigest()[:24]
    data = open(bundle, "rb").read()
    body = (f"--{boundary}\r\nContent-Disposition: form-data; name=\"bundle\"; filename=\"{os.path.basename(bundle)}\"\r\n"
            "Content-Type: application/octet-stream\r\n\r\n").encode() + data + f"\r\n--{boundary}--\r\n".encode()
    req = urllib.request.Request(
        "https://central.sonatype.com/api/v1/publisher/upload?publishingType=AUTOMATIC",
        data=body, method="POST",
        headers={"Authorization": f"Bearer {token}", "Content-Type": f"multipart/form-data; boundary={boundary}",
                 "User-Agent": AGENT})
    try:
        with urllib.request.urlopen(req, timeout=300) as r:
            deployment = r.read().decode().strip()
    except urllib.error.HTTPError as e:
        sys.exit(f"registries.py: the Central Portal refused the bundle: HTTP {e.code} {e.read().decode()[:500]}")
    print("Central Portal deployment", deployment)
    maven_wait(deployment, token)


# A deployment's states (the Central Portal's publisher API): validated
# and on its way (PUBLISHING: copied to repo1 within minutes to hours), or
# there; FAILED with its errors.
MAVEN_DONE = ("PUBLISHING", "PUBLISHED")


def maven_wait(deployment, token, most=1800, every=15):
    """Waits until the Central Portal has validated `deployment` — its
    state PUBLISHING or PUBLISHED — at most `most` seconds; fails on
    FAILED (with the portal's errors) or on the time running out, so a
    bundle the portal turns down does not pass for published."""
    deadline = time.monotonic() + most
    last = None
    while True:
        req = urllib.request.Request(
            f"https://central.sonatype.com/api/v1/publisher/status?id={urllib.parse.quote(deployment)}",
            data=b"", method="POST",
            headers={"Authorization": f"Bearer {token}", "User-Agent": AGENT})
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                info = json.loads(r.read().decode())
        except (urllib.error.URLError, TimeoutError, ValueError) as e:
            info = {"deploymentState": f"unknown ({e})"}
        state = info.get("deploymentState")
        if state != last:
            print(f"Central Portal deployment {deployment}: {state}")
            last = state
        if state in MAVEN_DONE:
            return
        if state == "FAILED":
            errors = json.dumps(info.get("errors", {}), indent=1)[:4000]
            sys.exit(f"registries.py: the Central Portal failed deployment {deployment}:\n{errors}")
        if time.monotonic() >= deadline:
            sys.exit(f"registries.py: deployment {deployment} still {state} after {most} s "
                     "(see central.sonatype.com, Deployments)")
        time.sleep(every)


# The database's notices: in each package that carries the engine (the
# section 7(b) term travels with every copy; PLAN.md §M28).
DATABASE_NOTICES = {"COPYING": "LICENSE", "COPYRIGHT": "COPYRIGHT", "THIRD_PARTY.md": "THIRD_PARTY.md"}


def crate_notices(path):
    subprocess.run([sys.executable, os.path.join(ROOT, "scripts", "sbom.py"), "notices", path],
                   check=True, timeout=600)


def npm_native(addon, plat, out):
    """`nucleus-db-<platform>-<arch>`: the addon alone, installed by npm
    only where it runs (`os`, `cpu`, `libc`) — as esbuild and swc ship
    their binaries (their packages' documented layout)."""
    system, cpu = plat.split("-", 1)
    version = driver_version("js")
    os.makedirs(out, exist_ok=True)
    with open(addon, "rb") as f, open(os.path.join(out, "nucleus.node"), "wb") as g:
        g.write(f.read())
    for name, src in DATABASE_NOTICES.items():
        with open(os.path.join(ROOT, src), "rb") as f, open(os.path.join(out, name), "wb") as g:
            g.write(f.read())
    crate_notices(os.path.join(out, "THIRD_PARTY_CRATES.md"))
    package = {
        "name": f"nucleus-db-{plat}",
        "version": version,
        "description": f"The nucleus database's embedded edition for nucleus-db, {plat} (installed by nucleus-db)",
        "license": "AGPL-3.0-only",
        "repository": {"type": "git", "url": "git+https://github.com/davidsarosi92/nucleus.git", "directory": "drivers/js"},
        "main": "nucleus.node",
        "files": ["nucleus.node", *DATABASE_NOTICES, "THIRD_PARTY_CRATES.md"],
        "os": [system],
        "cpu": [cpu],
    }
    if system == "linux":
        package["libc"] = ["glibc"]
    with open(os.path.join(out, "package.json"), "w", encoding="utf-8") as f:
        json.dump(package, f, indent=2)
        f.write("\n")
    with open(os.path.join(out, "README.md"), "w", encoding="utf-8") as f:
        f.write(f"# nucleus-db-{plat}\n\nThe embedded edition of nucleus (a database in this process) for "
                f"`nucleus-db` on {plat}.  Install `nucleus-db`; npm adds this package where it runs.\n")
    print(out, package["name"], version)


def npm_optional(path, plats):
    """The driver's package.json naming each platform's addon package as
    an optional dependency, at the driver's own version."""
    with open(path, encoding="utf-8") as f:
        package = json.load(f)
    package["optionalDependencies"] = {f"nucleus-db-{p}": package["version"] for p in plats}
    with open(path, "w", encoding="utf-8") as f:
        json.dump(package, f, indent=2)
        f.write("\n")
    print(path, package["optionalDependencies"])


def android_files(aar, out):
    """What Maven Central wants beside the AAR: its pom, a sources jar (the
    Java driver's and the Kotlin entry's sources), and a javadoc jar
    (a README — Central's rule for a library whose documentation is
    elsewhere)."""
    version = driver_version("android")
    base = os.path.join(out, f"nucleus-android-{version}")
    os.makedirs(out, exist_ok=True)
    with open(aar, "rb") as f, open(base + ".aar", "wb") as g:
        g.write(f.read())
    with open(base + ".pom", "w", encoding="utf-8") as f:
        f.write(f"""<?xml version="1.0" encoding="UTF-8"?>
<project xmlns="http://maven.apache.org/POM/4.0.0"
         xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"
         xsi:schemaLocation="http://maven.apache.org/POM/4.0.0 https://maven.apache.org/xsd/maven-4.0.0.xsd">
  <modelVersion>4.0.0</modelVersion>
  <groupId>{GROUP}</groupId>
  <artifactId>nucleus-android</artifactId>
  <version>{version}</version>
  <packaging>aar</packaging>
  <name>nucleus for Android</name>
  <description>The nucleus database inside an Android app: the embedded edition and the Java driver</description>
  <url>https://github.com/davidsarosi92/nucleus</url>
  <licenses>
    <license>
      <name>MIT AND AGPL-3.0-only</name>
      <url>https://github.com/davidsarosi92/nucleus/blob/main/COPYRIGHT</url>
    </license>
  </licenses>
  <developers>
    <developer>
      <name>Dávid Sárosi</name>
      <url>https://github.com/davidsarosi92</url>
    </developer>
  </developers>
  <scm>
    <url>https://github.com/davidsarosi92/nucleus-android</url>
    <connection>scm:git:https://github.com/davidsarosi92/nucleus-android.git</connection>
  </scm>
</project>
""")
    roots = [os.path.join(ROOT, "drivers/java/src/main/java"), os.path.join(ROOT, "drivers/android/nucleus/src/main/kotlin")]
    with zipfile.ZipFile(base + "-sources.jar", "w", zipfile.ZIP_DEFLATED) as z:
        for r in roots:
            for d, _, names in sorted(os.walk(r)):
                # The JDBC driver is not in the Android library (no java.sql there).
                if os.sep + os.path.join("org", "nucleusdb", "jdbc") in d:
                    continue
                for n in sorted(names):
                    full = os.path.join(d, n)
                    z.write(full, os.path.relpath(full, r))
        z.write(os.path.join(ROOT, "drivers/android/LICENSE"), "META-INF/LICENSE")
    with zipfile.ZipFile(base + "-javadoc.jar", "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("README.md", "The documentation of nucleus for Android: "
                   "https://github.com/davidsarosi92/nucleus/blob/main/drivers/android/README.md\n")
    print(sorted(os.listdir(out)))


def swift_package(manifest, zip_path, url):
    """The tag's Package.swift: the XCFramework from the release (SwiftPM
    downloads a binary target by URL and checks the zip's SHA-256), not
    from beside the manifest."""
    digest = hashlib.sha256(open(zip_path, "rb").read()).hexdigest()
    text = open(manifest, encoding="utf-8").read()
    present = re.compile(r"let embedded = FileManager\.default\.fileExists\(\s*atPath: [^\n]*\n?[^\n]*\)\n")
    local = '.binaryTarget(name: "NucleusEmbeddedBinary", path: "NucleusEmbedded.xcframework")'
    if not present.search(text) or local not in text:
        sys.exit(f"registries.py: {manifest} is not the manifest this rewrites (the engine's binary target)")
    text = present.sub("let embedded = true\n", text, count=1)
    text = text.replace(local, f'.binaryTarget(name: "NucleusEmbeddedBinary", url: "{url}", checksum: "{digest}")')
    open(manifest, "w", encoding="utf-8").write(text)
    print(manifest, url, digest)


def main(a):
    if a[:1] == ["versions"]:
        for r, n, v in versions():
            print(r, n, v)
    elif a[:1] == ["published"] and len(a) == 4:
        sys.exit(0 if published(*a[1:]) else 1)
    elif a[:1] == ["held"] and len(a) == 4:
        until = held(*a[1:])
        if until is None:
            sys.exit(1)
        print(f"{a[2]} {a[3]}: held back until {until} (scripts/registries.py HELD, HELD_REGISTRIES)")
        sys.exit(0)
    elif a[:1] == ["wheels"] and len(a) == 3:
        wheels(a[1], a[2])
    elif a[:1] == ["maven-bundle"] and len(a) >= 5:
        maven_bundle(a[1], a[2], a[3], a[4:])
    elif a[:1] == ["maven-upload"] and len(a) == 2:
        maven_upload(a[1])
    elif a[:1] == ["npm-native"] and len(a) == 4:
        npm_native(*a[1:])
    elif a[:1] == ["npm-optional"] and len(a) >= 3:
        npm_optional(a[1], a[2:])
    elif a[:1] == ["android-files"] and len(a) == 3:
        android_files(*a[1:])
    elif a[:1] == ["swift-package"] and len(a) == 4:
        swift_package(*a[1:])
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:])
