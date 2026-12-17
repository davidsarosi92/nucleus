#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# The SELinux policy module of the nucleus server (packaging/selinux, PLAN.md
# §M28 D5, gh #52) built into nucleus.pp, for scripts/package.sh's
# nucleus-selinux package:
#
#   scripts/selinux-policy.sh <out dir>
#
# Built with the policy development files of the oldest release supported,
# RHEL 8 (AlmaLinux 8's selinux-policy-devel; UBI has none): a module built
# against the oldest policy loads into the newer ones — RHEL 9 and 10,
# Fedora — which scripts/rhel-test.sh checks, each policy's neverallow rules
# asserted.  Where /usr/share/selinux/devel/Makefile is installed (a RHEL or
# Fedora machine), built there; elsewhere in a container (docker).  The
# compiler (checkmodule) is the check that the module is well formed.
set -euo pipefail

out=${1:?usage: scripts/selinux-policy.sh <out dir>}
root=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$out"
out=$(cd "$out" && pwd)
src="$root/packaging/selinux"
makefile=/usr/share/selinux/devel/Makefile

if [ -f "$makefile" ]; then
  work=$(mktemp -d)
  cp "$src"/nucleus.te "$src"/nucleus.fc "$src"/nucleus.if "$work/"
  make -s -C "$work" -f "$makefile" nucleus.pp
  cp "$work/nucleus.pp" "$out/"
  rm -r "$work"
else
  command -v docker >/dev/null || { echo "selinux-policy: neither $makefile nor docker" >&2; exit 1; }
  # Quay's AlmaLinux first (Docker Hub's pulls fail at times), then Docker Hub's.
  image=
  for i in 1 2 3 4 5; do
    for candidate in quay.io/almalinuxorg/almalinux:8 almalinux:8; do
      if timeout 600 docker pull -q "$candidate" >/dev/null; then image=$candidate; break 2; fi
    done
    [ "$i" = 5 ] || sleep 20
  done
  [ -n "$image" ] || { echo "selinux-policy: no AlmaLinux 8 image" >&2; exit 1; }
  timeout 900 docker run --rm -v "$src:/src:ro" -v "$out:/out" "$image" sh -euc "
    dnf install -y -q selinux-policy-devel >/dev/null
    mkdir /build && cp /src/nucleus.te /src/nucleus.fc /src/nucleus.if /build/
    make -s -C /build -f $makefile nucleus.pp
    cp /build/nucleus.pp /out/ && chmod 644 /out/nucleus.pp"
fi
[ -s "$out/nucleus.pp" ] || { echo "selinux-policy: no nucleus.pp" >&2; exit 1; }
echo "$out/nucleus.pp"
