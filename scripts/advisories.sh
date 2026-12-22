#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only
#
# Known vulnerabilities in what nucleus is built from and what its
# drivers and examples pull in (PLAN.md §M28): fails on any.
#
#   scripts/advisories.sh            # every part whose tools are here
#   ADVISORIES_STRICT=1 scripts/advisories.sh   # CI: a missing tool fails
#
# - Rust: every Cargo.lock of the repository (the workspace, fuzz/,
#   bench/*, examples/axum) by cargo-audit against the RustSec database,
#   yanked crates failing too.
# - The rest by OSV-Scanner (osv.dev, which carries GitHub's, PyPI's,
#   npm's and the others' advisories): the Maven projects as their pom.xml resolve
#   (drivers/java, drivers/hibernate, examples/spring-boot); the npm
#   packages (drivers/js, examples/express) and the Python ones
#   (drivers/django, examples/django) resolved here into a lock of their
#   own first — npm --package-lock-only, pip's install report — as the
#   repository keeps none; drivers/dart and examples/flutter by
#   `dart pub get` and `flutter pub get`.  Its exceptions, each with a
#   reason and an end: scripts/osv-scanner.toml.
#
# Tools: cargo-audit (`cargo install --locked cargo-audit`, or
# $CARGO_AUDIT), osv-scanner ($OSV_SCANNER, or on PATH); npm, python3,
# dart and flutter for their parts.  .github/workflows/advisories.yml
# runs it on every push and once a week: an advisory comes out without
# a change here.
set -uo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
strict=${ADVISORIES_STRICT:-0}
failed=()
skipped=()
tmp=$(mktemp -d)
trap 'rm -r "$tmp"' EXIT

missing() {
  if [ "$strict" = 1 ]; then
    failed+=("$1 (no $2)")
  else
    skipped+=("$1 (no $2)")
  fi
}

# --- Rust ------------------------------------------------------------
if [ -n "${CARGO_AUDIT:-}" ]; then
  audit=("$CARGO_AUDIT" audit)
elif cargo audit --version > /dev/null 2>&1; then
  audit=(cargo audit)
else
  audit=()
fi
if [ ${#audit[@]} -eq 0 ]; then
  missing "Rust" cargo-audit
else
  fetch=""
  for lock in $(git ls-files '*Cargo.lock'); do
    printf '== cargo audit: %s\n' "$lock"
    # (Its crates' index entries fetched first: cargo-audit's yanked check
    # reads them, and reports a crate it finds none of as missing.  Not
    # --locked: a lock outside the workspace names this checkout's crates
    # by the version they had when it was last updated — the lock put
    # back as it was.)
    cp "$lock" "$tmp/Cargo.lock"
    timeout 600 cargo fetch -q --manifest-path "$(dirname "$lock")/Cargo.toml" ||
      failed+=("cargo fetch $lock")
    cp "$tmp/Cargo.lock" "$lock"
    # shellcheck disable=SC2086 # ($fetch: no word or one)
    if ! timeout 600 "${audit[@]}" $fetch --file "$lock" --deny yanked; then
      failed+=("cargo audit $lock")
    fi
    fetch=--no-fetch
  done
fi

# --- the rest ----------------------------------------------------------
osv=${OSV_SCANNER:-}
if [ -z "$osv" ] && command -v osv-scanner > /dev/null; then
  osv=osv-scanner
fi
if [ -z "$osv" ]; then
  missing "Maven, npm, PyPI, pub" osv-scanner
else
  locks=()
  # A pom depending on a version of ours not on Maven Central yet (the
  # Hibernate dialect on the Java driver it is released with) is scanned
  # without that dependency: OSV-Scanner resolves it there, and fails
  # (404).  Its own dependencies are scanned by its own pom.
  for pom in drivers/java/pom.xml drivers/hibernate/pom.xml examples/spring-boot/pom.xml; do
    mkdir -p "$tmp/maven/$(dirname "$pom")"
    if python3 - "$pom" "$tmp/maven/$pom" <<'PY'
import re, sys
sys.path.insert(0, "scripts")
import registries
src, out = sys.argv[1:]
text = open(src, encoding="utf-8").read()
props = dict(re.findall(r"<([\w.-]+)>([^<]*)</\1>", text.split("<properties>", 1)[1].split("</properties>", 1)[0])) if "<properties>" in text else {}
dropped = []
def keep(m):
    block = m.group(0)
    g = re.search(r"<groupId>([^<]+)</groupId>", block)
    a = re.search(r"<artifactId>([^<]+)</artifactId>", block)
    v = re.search(r"<version>([^<]+)</version>", block)
    if not (g and a and v) or g.group(1) != "org.nucleusdb":
        return block
    version = re.sub(r"\$\{([^}]+)\}", lambda x: props.get(x.group(1), x.group(0)), v.group(1))
    name = f"{g.group(1)}:{a.group(1)}"
    # Only a version Maven Central answers is not there (404); an error
    # keeps the dependency, and the scan fails as before.
    try:
        if registries.published("maven", name, version):
            return block
    except SystemExit as e:
        print(e, file=sys.stderr)
        return block
    dropped.append(f"{name} {version}")
    return ""
text = re.sub(r"<dependency>.*?</dependency>", keep, text, flags=re.S)
if not dropped:
    sys.exit(1)
open(out, "w", encoding="utf-8").write(text)
print(f"advisories: {src} scanned without {', '.join(dropped)} (not on Maven Central yet)")
PY
    then
      locks+=(-L "pom.xml:$tmp/maven/$pom")
    else
      locks+=(-L "pom.xml:$pom")
    fi
  done
  if command -v npm > /dev/null; then
    for d in drivers/js examples/express; do
      mkdir -p "$tmp/$d"
      cp "$d/package.json" "$tmp/$d/"
      if (cd "$tmp/$d" && timeout 300 npm install --package-lock-only --ignore-scripts \
        --no-audit --no-fund --silent); then
        locks+=(-L "package-lock.json:$tmp/$d/package-lock.json")
      else
        failed+=("npm resolve $d")
      fi
    done
  else
    missing "npm packages" npm
  fi
  if command -v python3 > /dev/null; then
    # pip resolves what installing would take, without installing it.
    python3 -m venv "$tmp/venv" && "$tmp/venv/bin/pip" install -q --upgrade pip
    for spec in "-r examples/django/requirements.txt" "./drivers/django"; do
      name=$(echo "$spec" | tr -c 'a-z0-9\n' '_')
      # shellcheck disable=SC2086 # (the spec is words)
      if timeout 300 "$tmp/venv/bin/pip" install -q --dry-run --ignore-installed \
        --report "$tmp/$name.json" $spec; then
        # (The packages pip would take, but the directory given itself.)
        python3 -c '
import json, sys
for p in json.load(open(sys.argv[1]))["install"]:
    if "dir_info" not in p.get("download_info", {}):
        print(p["metadata"]["name"] + "==" + p["metadata"]["version"])
' "$tmp/$name.json" > "$tmp/$name.txt"
        locks+=(-L "requirements.txt:$tmp/$name.txt")
      else
        failed+=("pip resolve $spec")
      fi
    done
  else
    missing "Python packages" python3
  fi
  # Dart and Flutter: their pubspec.yaml alone, where they sit (the
  # example's path dependency on the driver kept).
  mkdir -p "$tmp/pub/drivers/dart" "$tmp/pub/examples/flutter"
  cp drivers/dart/pubspec.yaml "$tmp/pub/drivers/dart/"
  cp examples/flutter/pubspec.yaml "$tmp/pub/examples/flutter/"
  if command -v dart > /dev/null; then
    if (cd "$tmp/pub/drivers/dart" && timeout 300 dart pub get --no-precompile > /dev/null); then
      locks+=(-L "pubspec.lock:$tmp/pub/drivers/dart/pubspec.lock")
    else
      failed+=("dart resolve drivers/dart")
    fi
  else
    missing "drivers/dart" dart
  fi
  if command -v flutter > /dev/null; then
    if (cd "$tmp/pub/examples/flutter" && timeout 300 flutter pub get > /dev/null); then
      locks+=(-L "pubspec.lock:$tmp/pub/examples/flutter/pubspec.lock")
    else
      failed+=("flutter resolve examples/flutter")
    fi
  else
    missing "examples/flutter" flutter
  fi
  printf '== osv-scanner: %s\n' "${locks[*]}"
  # (Maven's dependencies resolved from Maven Central itself: deps.dev, the
  # default, lags behind a release of ours by hours.)
  timeout 900 "$osv" scan source --data-source=native --config=scripts/osv-scanner.toml "${locks[@]}"
  case $? in
    0) ;;
    1) failed+=("osv-scanner: vulnerabilities") ;;
    *) failed+=("osv-scanner: error") ;;
  esac
fi

[ ${#skipped[@]} -eq 0 ] || printf 'advisories: skipped: %s\n' "${skipped[@]}"
if [ ${#failed[@]} -gt 0 ]; then
  printf 'advisories: failed: %s\n' "${failed[@]}" >&2
  exit 1
fi
if [ ${#skipped[@]} -gt 0 ]; then
  echo "advisories: none known in the parts checked"
else
  echo "advisories: none known"
fi
