#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# The macOS installer (PLAN.md §M28 D5): a product archive of two
# packages — the programs (nucleus, ncsql in /usr/local/bin; the
# licence, notices and uninstall.sh in /usr/local/share/nucleus) and
# the service (no files: its postinstall runs `nucleus service install`,
# §M14.35), the second chosen by default (Customize unticks it).
# Unsigned yet: a Developer ID Installer certificate and notarization
# come with the maintainer's Apple account.
#
#   scripts/macos-pkg.sh <staged nucleus-<version> directory> <out.pkg> <arm64|x86_64>
#
# scripts/package.sh calls it for the macOS targets.
set -euo pipefail

stage=${1:?usage: scripts/macos-pkg.sh <staged dir> <out.pkg> <arch>}
out=${2:?usage: scripts/macos-pkg.sh <staged dir> <out.pkg> <arch>}
arch=${3:?usage: scripts/macos-pkg.sh <staged dir> <out.pkg> <arch>}
root=$(cd "$(dirname "$0")/.." && pwd)
src="$root/packaging/macos"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
work=$(mktemp -d)
trap 'rm -r "$work"' EXIT

# The programs' package.
mkdir -p "$work/root/usr/local/bin" "$work/root/usr/local/share/nucleus" "$work/pkgs" "$work/res"
install -m 755 "$stage/bin/nucleus" "$stage/bin/ncsql" "$work/root/usr/local/bin/"
for f in LICENSE COPYRIGHT THIRD_PARTY.md THIRD_PARTY_CRATES.md AUTHORS README.md; do
  install -m 644 "$stage/$f" "$work/root/usr/local/share/nucleus/"
done
install -m 755 "$src/uninstall.sh" "$work/root/usr/local/share/nucleus/"
# No extended attributes (they would travel as ._ files).
xattr -cr "$work/root" 2>/dev/null || true
export COPYFILE_DISABLE=1
pkgbuild --quiet --root "$work/root" --identifier org.nucleus.programs --version "$version" \
  --install-location / --ownership recommended "$work/pkgs/programs.pkg"

# The service's: its script alone.
mkdir -p "$work/scripts"
install -m 755 "$src/scripts/postinstall" "$work/scripts/"
pkgbuild --quiet --nopayload --scripts "$work/scripts" --identifier org.nucleus.service \
  --version "$version" "$work/pkgs/service.pkg"

# The product: its outline and pages, the version and architecture in.
for f in distribution.xml welcome.html conclusion.html; do
  sed -e "s/@VERSION@/$version/g" -e "s/@ARCH@/$arch/g" "$src/$f" > "$work/res/$f"
done
productbuild --quiet --distribution "$work/res/distribution.xml" --resources "$work/res" \
  --package-path "$work/pkgs" "$out"
echo "$out"
