#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# Builds a release of the `nucleus` binary for one Rust target and packs it
# for that platform (PLAN.md, "Packaging and install").
#
#   scripts/package.sh <rust-target> [<out-dir>]      (default out-dir: dist)
#
# Linux and macOS: nucleus-<version>-<os>-<arch>[-musl].tar.gz
# Windows:         nucleus-<version>-windows-<arch>.zip, and where WiX v5 is
#                  installed the installer nucleus-<version>-windows-<arch>.msi
# macOS:           also the installer nucleus-<version>-macos-<arch>.pkg
# musl targets also produce the d-os app archive:
#                  nucleus-<version>-d-os-<arch>.tar.gz (manifest included)
# and, where dpkg-deb / rpmbuild are installed, Linux packages of the
# static binaries (any distribution's): nucleus_<version>_<arch>.deb,
#                  nucleus-<version>-1.<arch>.rpm
# Every archive has one top directory, nucleus-<version>/, with bin/ inside.
set -euo pipefail

target=${1:?usage: scripts/package.sh <rust-target> [<out-dir>]}
out=${2:-dist}
root=$(cd "$(dirname "$0")/.." && pwd)
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
name="nucleus-$version"
# Where cargo builds (CARGO_TARGET_DIR, as cargo takes it).
tdir=${CARGO_TARGET_DIR:-$root/target}

cargo build --release --locked --target "$target" --bin nucleus --bin ncsql --manifest-path "$root/Cargo.toml"
case "$target" in
  *-linux-musl) # the d-os settings service ships in the d-os archive
    cargo build --release --locked --target "$target" --bin nucleus-settings --manifest-path "$root/Cargo.toml" ;;
esac

arch=${target%%-*}
exe=nucleus; shell=ncsql
case "$target" in
  *-linux-musl)
    kinds="linux-musl d-os"
    if command -v dpkg-deb >/dev/null; then kinds="$kinds deb"; else echo "package.sh: no dpkg-deb, no .deb" >&2; fi
    if command -v rpmbuild >/dev/null; then kinds="$kinds rpm"; else echo "package.sh: no rpmbuild, no .rpm" >&2; fi ;;
  *-linux-gnu)    kinds="linux" ;;
  *-apple-darwin) kinds="macos" ;;
  *-windows-*)    kinds="windows"; exe=nucleus.exe; shell=ncsql.exe ;;
  *) echo "package.sh: no packaging rule for $target" >&2; exit 1 ;;
esac
bin="$tdir/$target/release/$exe"

# The packages' scripts for the service (PLAN.md §M14.35): `nucleus service
# install` at install and upgrade (NUCLEUS_SERVICE=no skips it;
# NUCLEUS_SERVICE_OPTIONS adds its options, --listen, --start …;
# NUCLEUS_PASSWORD gives the first password), `uninstall` at removal (the
# settings and data kept).  A service that cannot be installed does not
# fail the package: why is said, and how to try again.
service_scripts() { # deb <DEBIAN dir> | rpm
  local install='if [ "${NUCLEUS_SERVICE:-yes}" != no ]; then
  /usr/bin/nucleus service install ${NUCLEUS_SERVICE_OPTIONS:-} ||
    echo "nucleus: the service was not installed (above); to try again: sudo nucleus service install" >&2
fi'
  local remove='/usr/bin/nucleus service uninstall || true'
  case $1 in
    deb)
      printf '#!/bin/sh\nset -e\nif [ "$1" = configure ]; then\n%s\nfi\nexit 0\n' "$install" >"$2/postinst"
      printf '#!/bin/sh\nset -e\ncase "$1" in remove|deconfigure) %s ;; esac\nexit 0\n' "$remove" >"$2/prerm"
      printf '#!/bin/sh\nset -e\nif [ "$1" = purge ]; then\n  rm -f /etc/nucleus/nucleus.conf /etc/nucleus/nucleus.initial-password\n  rmdir /etc/nucleus 2>/dev/null || true\n  echo "nucleus: its data in /var/lib/nucleus is kept: remove it when it is not needed" >&2\nfi\nexit 0\n' >"$2/postrm"
      chmod 755 "$2/postinst" "$2/prerm" "$2/postrm" ;;
    rpm)
      # %post at install (1) and upgrade (2); %preun at the last removal (0).
      printf '%%post\n%s\n%%preun\nif [ "$1" -eq 0 ]; then %s; fi\n' "$install" "$remove" ;;
  esac
}

mkdir -p "$out"
out=$(cd "$out" && pwd)
# The third-party crates compiled into the programs: their licences' texts
# and notices, in every package (PLAN.md §M28; scripts/sbom.py).
py=
for c in python3 python; do "$c" -c 'import sys' 2>/dev/null && { py=$c; break; }; done
[ -n "$py" ] || { echo "package.sh: no Python for scripts/sbom.py" >&2; exit 1; }
crates=$(mktemp)
"$py" "$root/scripts/sbom.py" notices "$crates"
summary="A database: SQL, documents, vectors and text search in one engine"
for kind in $kinds; do
  stage=$(mktemp -d)
  case $kind in
    deb)
      case $arch in x86_64) da=amd64 ;; aarch64) da=arm64 ;; i686) da=i386 ;; esac
      file="nucleus_${version}_$da.deb"
      pkg="$stage/pkg"
      mkdir -p "$pkg/DEBIAN" "$pkg/usr/bin" "$pkg/usr/share/doc/nucleus"
      cp "$bin" "$tdir/$target/release/$shell" "$pkg/usr/bin/"
      cat "$root/COPYRIGHT" "$root/LICENSE" "$root/THIRD_PARTY.md" >"$pkg/usr/share/doc/nucleus/copyright"
      cp "$crates" "$pkg/usr/share/doc/nucleus/THIRD_PARTY_CRATES.md"
      cat > "$pkg/DEBIAN/control" <<CONTROL
Package: nucleus
Version: $version
Architecture: $da
Maintainer: nucleus <nucleus@users.noreply.github.com>
Section: database
Priority: optional
Homepage: https://github.com/davidsarosi92/nucleus
Description: $summary
 The nucleus command (server, SQL shell, tools) and ncsql, statically
 linked.
CONTROL
      # The machine's service (PLAN.md §M14.35): installed, or upgraded
      # in place, by `nucleus service install` — its settings and data
      # kept by an upgrade and by a removal.
      service_scripts deb "$pkg/DEBIAN"
      dpkg-deb --root-owner-group -Zgzip --build "$pkg" "$out/$file" >/dev/null
      rm -rf "$stage"; echo "$out/$file"; continue ;;
    rpm)
      file="nucleus-$version-1.$arch.rpm"
      mkdir -p "$stage/files"
      cp "$bin" "$tdir/$target/release/$shell" "$stage/files/"
      cp "$root/LICENSE" "$root/COPYRIGHT" "$root/THIRD_PARTY.md" "$stage/files/"
      cp "$crates" "$stage/files/THIRD_PARTY_CRATES.md"
      cat > "$stage/nucleus.spec" <<SPEC
Name: nucleus
Version: $version
Release: 1
Summary: $summary
License: AGPL-3.0-only
URL: https://github.com/davidsarosi92/nucleus
%define debug_package %{nil}
%define __strip /bin/true
%global _build_id_links none
%description
The nucleus command (server, SQL shell, tools) and ncsql, statically linked.
%install
mkdir -p %{buildroot}/usr/bin %{buildroot}/usr/share/licenses/nucleus
install -m 755 $stage/files/nucleus $stage/files/ncsql %{buildroot}/usr/bin/
install -m 644 $stage/files/LICENSE $stage/files/COPYRIGHT $stage/files/THIRD_PARTY.md $stage/files/THIRD_PARTY_CRATES.md %{buildroot}/usr/share/licenses/nucleus/
$(service_scripts rpm)
%files
/usr/bin/nucleus
/usr/bin/ncsql
%license /usr/share/licenses/nucleus/LICENSE
%license /usr/share/licenses/nucleus/COPYRIGHT
%license /usr/share/licenses/nucleus/THIRD_PARTY.md
%license /usr/share/licenses/nucleus/THIRD_PARTY_CRATES.md
SPEC
      rpmbuild -bb --quiet --target "$arch" --define "_topdir $stage/rpm" "$stage/nucleus.spec" >/dev/null
      mv "$stage/rpm/RPMS/$arch/$file" "$out/"
      rm -rf "$stage"; echo "$out/$file"; continue ;;
  esac
  mkdir -p "$stage/$name/bin"
  cp "$bin" "$tdir/$target/release/$shell" "$stage/$name/bin/"
  cp "$root/LICENSE" "$root/COPYRIGHT" "$root/THIRD_PARTY.md" "$root/AUTHORS" "$root/README.md" "$stage/$name/"
  cp "$crates" "$stage/$name/THIRD_PARTY_CRATES.md"
  case $kind in
    linux)      file="$name-linux-$arch.tar.gz" ;;
    linux-musl) file="$name-linux-$arch-musl.tar.gz" ;;
    macos)      file="$name-macos-$arch.tar.gz" ;;
    d-os)
      # d-os names the 32-bit x86 architecture i386.
      dos_arch=$arch; [ "$arch" = i686 ] && dos_arch=i386
      file="$name-d-os-$dos_arch.tar.gz"
      cp "$root/integrations/d-os/nucleus.dos-app" "$stage/$name/.dos-app"
      cp "$tdir/$target/release/nucleus-settings" "$stage/$name/bin/" ;;
    windows)    file="$name-windows-$arch.zip" ;;
  esac
  if [ "$kind" = windows ]; then
    # Nothing to install beside the programs: the C runtime linked in
    # (.cargo/config.toml), so no Visual C++ runtime DLL imported — a fresh
    # Windows has none (0.1.0's installer failed there).
    for f in "$stage/$name/bin/"*.exe; do
      if LC_ALL=C grep -a -q -i -E "(vcruntime|msvcp)[0-9_]*\.dll" "$f"; then
        echo "package.sh: $(basename "$f") imports the Visual C++ runtime (not linked in: RUSTFLAGS replacing .cargo/config.toml?)" >&2
        exit 1
      fi
    done
    (cd "$stage" && powershell -NoProfile -Command "Compress-Archive -Path '$name' -DestinationPath '$file'")
    mv "$stage/$file" "$out/"
    # The installer (PLAN.md §M28 D5), where WiX v5 is installed: the same
    # files, the service registered (packaging/windows/nucleus.wxs).
    if command -v wix >/dev/null; then
      msi="$name-windows-$arch.msi"
      wix build -arch x64 -pdbtype none -ext WixToolset.UI.wixext -ext WixToolset.Util.wixext \
        -d "Version=${version%%-*}" -d "Stage=$(cygpath -w "$stage/$name")" \
        "$(cygpath -w "$root/packaging/windows/nucleus.wxs")" -o "$(cygpath -w "$out/$msi")"
      echo "$out/$msi"
    else
      echo "package.sh: no wix, no .msi" >&2
    fi
  else
    tar -C "$stage" -czf "$out/$file" "$name"
    # The installer (PLAN.md §M28 D5): the programs, and the service by
    # default (packaging/macos, scripts/macos-pkg.sh).
    if [ "$kind" = macos ]; then
      if command -v pkgbuild >/dev/null; then
        pkg_arch=$arch; [ "$arch" = aarch64 ] && pkg_arch=arm64
        "$root/scripts/macos-pkg.sh" "$stage/$name" "$out/$name-macos-$arch.pkg" "$pkg_arch"
      else
        echo "package.sh: no pkgbuild, no .pkg" >&2
      fi
    fi
  fi
  rm -rf "$stage"
  echo "$out/$file"
done
