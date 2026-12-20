#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# packaging/digitalocean/user-data.sh end to end (PLAN.md §M28 D5), on this
# machine as on a Droplet's first boot: a loop device as the Block Storage
# volume, a stub of the metadata service naming 127.0.0.1 as the VPC
# address, the repository at <base URL> (package-repos-test.sh's, or the
# published one).  Then: formatted and mounted at /var/lib/nucleus, the
# service tied to the mount, its first query with the password made; run
# again — nothing doubled, the data kept; a new "Droplet" (the package
# purged, the mount and its settings gone) given the same volume — not
# formatted, the database and its users there.  Changes the machine: for
# CI's runners (Linux, systemd, root or passwordless sudo); what an
# earlier test left in /var/lib/nucleus is moved aside and put back.
#
#   scripts/digitalocean-test.sh <repository base URL>
set -euo pipefail

base=${1:?usage: scripts/digitalocean-test.sh <repository base URL>}
root=$(cd "$(dirname "$0")/.." && pwd)
[ -d /run/systemd/system ] || { echo "digitalocean-test: needs systemd" >&2; exit 1; }
as_root() { if [ "$(id -u)" = 0 ]; then "$@"; else sudo "$@"; fi; }
home=/var/lib/nucleus
first="SELECT 'installed' AS x"
# The package gone as from a new Droplet: its settings and first password too.
purge() {
  if command -v dpkg >/dev/null 2>&1; then
    as_root dpkg --purge nucleus
  else
    as_root dnf remove -y -q nucleus
    as_root rm -f /etc/nucleus/nucleus.conf /etc/nucleus/nucleus.initial-password
  fi
}

work=$(mktemp -d)
aside=
dev=
server=
cleanup() {
  set +e
  [ -n "$server" ] && kill "$server" 2>/dev/null
  as_root nucleus service uninstall >/dev/null 2>&1
  purge >/dev/null 2>&1
  findmnt -rn "$home" >/dev/null && as_root umount "$home"
  [ -n "$dev" ] && as_root losetup -d "$dev"
  as_root sed -i -e "\\#[[:space:]]${home}[[:space:]]#d" -e "\\#[[:space:]]/mnt/test[[:space:]]#d" /etc/fstab
  as_root rmdir /mnt/test 2>/dev/null
  as_root rm -f /etc/systemd/system/nucleus.service.d/volume.conf
  as_root rmdir /etc/systemd/system/nucleus.service.d 2>/dev/null
  as_root systemctl daemon-reload
  as_root rmdir "$home" 2>/dev/null
  [ -n "$aside" ] && as_root mv "$aside" "$home"
  # The repository, served only while the test runs: no later apt or dnf
  # run of this machine should look for it.
  as_root rm -f /etc/apt/sources.list.d/nucleus.sources /etc/apt/preferences.d/nucleus.pref /etc/apt/keyrings/nucleus.asc /etc/yum.repos.d/nucleus.repo
  rm -f "$work/volume.img" "$work/meta/metadata/v1/interfaces/private/0/ipv4/address"
}
trap cleanup EXIT

# What an earlier test left (the .deb removed, not purged): purged, its
# data moved aside.
purge >/dev/null 2>&1 || true
if [ -e "$home" ]; then
  aside="$home.before-digitalocean-test"
  as_root mv "$home" "$aside"
fi

truncate -s 256M "$work/volume.img"
dev=$(as_root losetup -f --show "$work/volume.img")
mkdir -p "$work/meta/metadata/v1/interfaces/private/0/ipv4"
printf '127.0.0.1' >"$work/meta/metadata/v1/interfaces/private/0/ipv4/address"
port=18097
(cd "$work/meta" && exec python3 -m http.server "$port" --bind 127.0.0.1) >/dev/null 2>&1 &
server=$!
for _ in $(seq 50); do curl -fs "http://127.0.0.1:$port/metadata/v1/interfaces/private/0/ipv4/address" >/dev/null && break; sleep 0.2; done

user_data() {
  as_root env NUCLEUS_VOLUME=test NUCLEUS_VOLUME_DEVICE="$dev" NUCLEUS_REPO_URL="$base" \
    NUCLEUS_METADATA_URL="http://127.0.0.1:$port/metadata/v1" sh "$root/packaging/digitalocean/user-data.sh"
}
query() { # <password> <sql> <expected>
  local out=
  for _ in $(seq 120); do
    if out=$(nucleus sql -h 127.0.0.1:20035 -U admin --password "$1" -c "$2" 2>&1) && grep -q "$3" <<<"$out"; then
      return 0
    fi
    sleep 0.5
  done
  echo "digitalocean-test: no answer to $2: $out" >&2
  as_root journalctl -u nucleus --no-pager -n 50 >&2 || true
  exit 1
}
password() { as_root sed -n 's/^password = //p' /etc/nucleus/nucleus.initial-password; }

echo "== the first boot"
user_data
[ "$(findmnt -rn -o SOURCE "$home")" = "$dev" ] || { echo "digitalocean-test: the volume is not at $home" >&2; exit 1; }
grep -q "$home" <<<"$(systemctl show nucleus -p RequiresMountsFor)" ||
  { echo "digitalocean-test: the service does not require the mount" >&2; exit 1; }
as_root grep -q "^listen = 127.0.0.1:20035" /etc/nucleus/nucleus.conf ||
  { echo "digitalocean-test: not listening on the metadata's address" >&2; as_root cat /etc/nucleus/nucleus.conf >&2; exit 1; }
pw=$(password)
query "$pw" "$first" installed
query "$pw" "CREATE TABLE kept (x INT); INSERT INTO kept VALUES (42); SELECT 'made' AS m" made

echo "== run again"
user_data
[ "$(grep -c "[[:space:]]${home}[[:space:]]" /etc/fstab)" = 1 ] || { echo "digitalocean-test: /etc/fstab's line doubled" >&2; exit 1; }
query "$pw" "SELECT x FROM kept" 42

echo "== a new Droplet, the same volume (mounted by DigitalOcean under /mnt)"
as_root nucleus service uninstall
purge
as_root umount "$home"
as_root sed -i "\\#[[:space:]]${home}[[:space:]]#d" /etc/fstab
as_root rm -f /etc/systemd/system/nucleus.service.d/volume.conf
as_root systemctl daemon-reload
# "Automatically Format & Mount": the volume at /mnt/<name>, its line in
# /etc/fstab as DigitalOcean writes it.
as_root mkdir -p /mnt/test
as_root mount "$dev" /mnt/test
printf '%s /mnt/test ext4 defaults,nofail,discard,noatime 0 2\n' "$dev" | as_root tee -a /etc/fstab >/dev/null
out=$(user_data 2>&1) || { echo "$out" >&2; exit 1; }
echo "$out"
grep -q "has a filesystem (ext4) already: kept" <<<"$out" || { echo "digitalocean-test: the volume was formatted again" >&2; exit 1; }
if findmnt -rn /mnt/test >/dev/null || grep -q "^[^#].*[[:space:]]/mnt/test[[:space:]]" /etc/fstab; then
  echo "digitalocean-test: still mounted at /mnt/test, or its line in /etc/fstab" >&2; exit 1
fi
query "$pw" "SELECT x FROM kept" 42
echo "digitalocean-test: ok"
