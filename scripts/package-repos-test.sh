#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# The apt and dnf repositories end to end (PLAN.md §M28 D5): built by
# scripts/package-repos.sh from the packages just made, signed with a
# throwaway key — twice, as an update would (indexes rebuilt, nothing
# doubled) — served over HTTP, then `apt install nucleus` in a Debian
# container and `dnf install nucleus` in a Fedora one, each checking the
# repository's signature (and dnf each package's: the key imported), as
# the page tells users to set them up; the signatures verified by gpgv.
#
# On Linux with docker, apt-ftparchive, createrepo_c, rpmsign, gpg:
#
#   scripts/package-repos-test.sh <dist dir>
set -euo pipefail

dist=${1:?usage: scripts/package-repos-test.sh <dist>}
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
export GNUPGHOME="$work/gnupg"
mkdir -m 700 "$GNUPGHOME"
echo "throwaway" > "$work/pass"
gpg --batch --pinentry-mode loopback --passphrase-file "$work/pass" \
  --quick-generate-key "nucleus test signing <test@example.invalid>" rsa3072 sign 1d 2>/dev/null
key=$(gpg --batch --with-colons --list-secret-keys | awk -F: '/^fpr/{print $10; exit}')

port=18099
base="http://127.0.0.1:$port"
export NUCLEUS_GPG_KEY=$key NUCLEUS_GPG_PASSPHRASE_FILE="$work/pass"
"$root/scripts/package-repos.sh" "$dist" "$work/tree" "$base"
"$root/scripts/package-repos.sh" "$dist" "$work/tree" "$base"
n=$(find "$work/tree/apt/pool" -name '*.deb' | wc -l)
[ "$n" = "$(find "$dist" -maxdepth 1 -name '*.deb' | wc -l)" ] || { echo "package-repos-test: $n .deb after building twice" >&2; exit 1; }

(cd "$work/tree" && exec python3 -m http.server "$port" --bind 127.0.0.1) >/dev/null 2>&1 &
server=$!
trap 'kill $server 2>/dev/null || true' EXIT
for _ in $(seq 50); do curl -fs "$base/nucleus.asc" >/dev/null && break; sleep 0.2; done

first="SELECT 'installed' AS x"
echo "== apt"
docker run --rm --network host -e NUCLEUS_SERVICE=no debian:stable-slim sh -euc "
  apt-get update -qq >/dev/null && apt-get install -y -qq curl ca-certificates >/dev/null
  install -d /etc/apt/keyrings
  curl -fsSLo /etc/apt/keyrings/nucleus.asc $base/nucleus.asc
  curl -fsSLo /etc/apt/sources.list.d/nucleus.sources $base/nucleus.sources
  apt-get update -qq
  apt-get install -y -qq nucleus >/dev/null
  nucleus sql :memory: -c \"$first\"" | grep -q installed

echo "== dnf"
docker run --rm --network host -e NUCLEUS_SERVICE=no fedora:latest sh -euc "
  curl -fsSLo /etc/yum.repos.d/nucleus.repo $base/nucleus.repo
  dnf install -y -q nucleus >/dev/null
  rpm -q gpg-pubkey >/dev/null
  nucleus sql :memory: -c \"$first\"" | grep -q installed

# The signatures themselves, as a user's gpg sees them: the published
# key (a file: gpgv seeks in its keyring, a pipe will not do).
gpg --batch --yes --dearmor -o "$work/key.gpg" "$work/tree/nucleus.asc"
gpgv --keyring "$work/key.gpg" "$work/tree/apt/dists/stable/InRelease" 2>"$work/gpgv.err" ||
  { cat "$work/gpgv.err" >&2; echo "package-repos-test: InRelease's signature does not verify" >&2; exit 1; }
for d in "$work"/tree/rpm/*/; do
  gpgv --keyring "$work/key.gpg" "$d/repodata/repomd.xml.asc" "$d/repodata/repomd.xml" 2>"$work/gpgv.err" ||
    { cat "$work/gpgv.err" >&2; echo "package-repos-test: $d's repomd.xml signature does not verify" >&2; exit 1; }
done
kill $server 2>/dev/null || true
rm -r "$work"
echo "package-repos-test: all passed"
