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
# and, with NUCLEUS_SELINUX_PP naming the SELinux policy module built by
# scripts/selinux-policy.sh, its package beside the .rpm (every .rpm
# recommends it where SELinux's targeted policy is installed):
#                  nucleus-selinux-<version>-1.noarch.rpm
# Linux (glibc), macOS and Windows: also the bridge to ODBC drivers
# (editions/odbc; it loads them, which a static program cannot):
#                  nucleus-odbc-<version>-<os>-<arch>.tar.gz or .zip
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
  *) cargo build --release --locked --target "$target" --bin nucleus-odbc --manifest-path "$root/Cargo.toml" ;;
esac

arch=${target%%-*}
exe=nucleus; shell=ncsql
case "$target" in
  *-linux-musl)
    kinds="linux-musl d-os"
    if command -v dpkg-deb >/dev/null; then kinds="$kinds deb"; else echo "package.sh: no dpkg-deb, no .deb" >&2; fi
    if command -v rpmbuild >/dev/null; then kinds="$kinds rpm"; else echo "package.sh: no rpmbuild, no .rpm" >&2; fi
    if [ -z "${NUCLEUS_SELINUX_PP:-}" ]; then
      echo "package.sh: no NUCLEUS_SELINUX_PP (scripts/selinux-policy.sh), no nucleus-selinux .rpm" >&2
    elif [ ! -s "$NUCLEUS_SELINUX_PP" ]; then
      echo "package.sh: NUCLEUS_SELINUX_PP=$NUCLEUS_SELINUX_PP: no such module" >&2; exit 1
    fi ;;
  *-linux-gnu)    kinds="linux odbc" ;;
  *-apple-darwin) kinds="macos odbc" ;;
  *-windows-*)    kinds="windows odbc"; exe=nucleus.exe; shell=ncsql.exe ;;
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

# The SELinux policy's package (PLAN.md §M28 D5, gh #52; packaging/selinux):
# the module installed at priority 200 (a package's, above the system
# policy's 100, below an administrator's 400), the ports 20035-20040 given
# nucleus_port_t, nucleus's files relabelled, and the service restarted at
# the first install so that it runs as nucleus_t; all undone at its removal
# — in %preun, while the tools it needs are surely there, the services
# stopped first (a process left running as nucleus_t once the type is
# gone is unlabeled_t, and systemd can no longer stop it: seen on
# AlmaLinux 9) and started again after, as unconfined_service_t; and the
# ports an administrator gave nucleus_port_t (an instance's, as `nucleus
# service install` notes) given back, for a module whose type they use
# cannot be removed.
# Without SELinux running (a container), the module and the ports go into
# the policy store alone.  The spec's lines.
selinux_spec() {
  local paths="/usr/bin/nucleus /usr/local/lib/nucleus /etc/nucleus /var/lib/nucleus /var/lib/nucleus-* /var/log/nucleus"
  local restart='if [ -d /run/systemd/system ]; then systemctl try-restart "nucleus.service" "nucleus-*.service" >/dev/null 2>&1 || :; fi'
  printf '%s\n' \
    '%package selinux' \
    'Summary: SELinux policy for the nucleus server' \
    'BuildArch: noarch' \
    'Requires: nucleus = %{version}-%{release}' \
    'Requires: selinux-policy-targeted' \
    'Requires(post): selinux-policy-targeted policycoreutils policycoreutils-python-utils libselinux-utils' \
    'Requires(preun): policycoreutils policycoreutils-python-utils libselinux-utils' \
    '%description selinux' \
    'The nucleus service confined by SELinux: run as nucleus_t, with its own' \
    'files (/etc/nucleus, /var/lib/nucleus) and ports (20035-20040), instead' \
    'of unconfined_service_t.' \
    '%post selinux' \
    'semodule -n -s targeted -X 200 -i /usr/share/selinux/packages/targeted/nucleus.pp.bz2 ||' \
    '  { echo "nucleus-selinux: the policy module was not installed (above)" >&2; exit 0; }' \
    'semanage port -N -a -t nucleus_port_t -p tcp 20035-20040 2>/dev/null ||' \
    '  semanage port -N -m -t nucleus_port_t -p tcp 20035-20040 ||' \
    '  echo "nucleus-selinux: the ports 20035-20040 were not labelled (above)" >&2' \
    'if selinuxenabled; then' \
    '  load_policy || :' \
    "  restorecon -R -i $paths || :" \
    "  if [ \"\$1\" -eq 1 ]; then $restart; fi" \
    'fi' \
    '%preun selinux' \
    'if [ "$1" -eq 0 ]; then' \
    '  running=' \
    '  if selinuxenabled && [ -d /run/systemd/system ]; then' \
    "    running=\$(systemctl list-units --state=active --plain --no-legend 'nucleus.service' 'nucleus-*.service' 2>/dev/null | awk '{print \$1}')" \
    '    [ -z "$running" ] || systemctl stop $running || :' \
    '  fi' \
    '  semanage port -N -d -p tcp 20035-20040 2>/dev/null || :' \
    "  semanage port -E 2>/dev/null | awk '/-t nucleus_port_t/ { for (i = 1; i < NF; i++) if (\$i == \"-p\") print \$(i + 1), \$NF }' |" \
    '    while read -r proto port; do' \
    '      semanage port -N -d -p "$proto" "$port" &&' \
    '        echo "nucleus-selinux: port $port ($proto), given nucleus_port_t here, given back" >&2' \
    '    done' \
    '  semodule -n -s targeted -X 200 -r nucleus >/dev/null ||' \
    '    echo "nucleus-selinux: the policy module was not removed (above)" >&2' \
    '  if selinuxenabled; then' \
    '    load_policy || :' \
    "    restorecon -R -i $paths || :" \
    '    [ -z "$running" ] || systemctl start $running || :' \
    '  fi' \
    'fi' \
    '%files selinux' \
    '/usr/share/selinux/packages/targeted/nucleus.pp.bz2' \
    '/usr/share/selinux/devel/include/distributed/nucleus.if' \
    '%license /usr/share/licenses/nucleus-selinux/LICENSE' \
    '%license /usr/share/licenses/nucleus-selinux/COPYRIGHT' \
    '%license /usr/share/licenses/nucleus-selinux/THIRD_PARTY.md' \
    '%license /usr/share/licenses/nucleus-selinux/THIRD_PARTY_CRATES.md'
}

mkdir -p "$out"
out=$(cd "$out" && pwd)
# The third-party crates compiled into the programs: their licences' texts
# and notices, in every package (PLAN.md §M28; scripts/sbom.py).
py=
for c in python3 python; do "$c" -c 'import sys' 2>/dev/null && { py=$c; break; }; done
[ -n "$py" ] || { echo "package.sh: no Python for scripts/sbom.py" >&2; exit 1; }
# Made in a directory of its own and given 0644: mktemp's file is 0600,
# and cp keeps that — 0.3.1's tarballs, .deb and image carried it
# readable by its owner alone.
cratesdir=$(mktemp -d)
crates=$cratesdir/THIRD_PARTY_CRATES.md
"$py" "$root/scripts/sbom.py" notices "$crates"
chmod 644 "$crates"
# Every file of a package readable by all: what it installs is for every
# user of the machine (a container's too, run as another user than root).
all_readable() {
  unreadable=$(find "$1" -type f ! -perm -444)
  [ -z "$unreadable" ] || { echo "package.sh: not readable by all:" "$unreadable" >&2; exit 1; }
}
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
      all_readable "$pkg"
      dpkg-deb --root-owner-group -Zgzip --build "$pkg" "$out/$file" >/dev/null
      rm -rf "$stage"; echo "$out/$file"; continue ;;
    rpm)
      file="nucleus-$version-1.$arch.rpm"
      mkdir -p "$stage/files"
      cp "$bin" "$tdir/$target/release/$shell" "$stage/files/"
      cp "$root/LICENSE" "$root/COPYRIGHT" "$root/THIRD_PARTY.md" "$stage/files/"
      cp "$crates" "$stage/files/THIRD_PARTY_CRATES.md"
      # The SELinux policy's package, where its module was built (on
      # x86_64 alone: noarch, one for every architecture's nucleus, which
      # recommends it where the targeted policy is installed).
      selinux_install='' selinux=''
      if [ -n "${NUCLEUS_SELINUX_PP:-}" ]; then
        bzip2 -9c "$NUCLEUS_SELINUX_PP" > "$stage/files/nucleus.pp.bz2"
        cp "$root/packaging/selinux/nucleus.if" "$stage/files/"
        selinux_install="install -D -m 644 $stage/files/nucleus.pp.bz2 %{buildroot}/usr/share/selinux/packages/targeted/nucleus.pp.bz2
install -D -m 644 $stage/files/nucleus.if %{buildroot}/usr/share/selinux/devel/include/distributed/nucleus.if
mkdir -p %{buildroot}/usr/share/licenses/nucleus-selinux
install -m 644 $stage/files/LICENSE $stage/files/COPYRIGHT $stage/files/THIRD_PARTY.md $stage/files/THIRD_PARTY_CRATES.md %{buildroot}/usr/share/licenses/nucleus-selinux/"
        selinux=$(selinux_spec)
      fi
      cat > "$stage/nucleus.spec" <<SPEC
Name: nucleus
Version: $version
Release: 1
Summary: $summary
License: AGPL-3.0-only
URL: https://github.com/davidsarosi92/nucleus
Recommends: (nucleus-selinux if selinux-policy-targeted)
%define debug_package %{nil}
%define __strip /bin/true
%global _build_id_links none
%description
The nucleus command (server, SQL shell, tools) and ncsql, statically linked.
%install
mkdir -p %{buildroot}/usr/bin %{buildroot}/usr/share/licenses/nucleus
install -m 755 $stage/files/nucleus $stage/files/ncsql %{buildroot}/usr/bin/
install -m 644 $stage/files/LICENSE $stage/files/COPYRIGHT $stage/files/THIRD_PARTY.md $stage/files/THIRD_PARTY_CRATES.md %{buildroot}/usr/share/licenses/nucleus/
$selinux_install
$(service_scripts rpm)
%files
/usr/bin/nucleus
/usr/bin/ncsql
%license /usr/share/licenses/nucleus/LICENSE
%license /usr/share/licenses/nucleus/COPYRIGHT
%license /usr/share/licenses/nucleus/THIRD_PARTY.md
%license /usr/share/licenses/nucleus/THIRD_PARTY_CRATES.md
$selinux
SPEC
      # The v4 format (rpm 6 builds v6 by default, as the runners' does):
      # rpm 4.14 / 4.16 (RHEL 8 / 9) find no signature on a v6 package
      # signed as rpm 6 signs it, and dnf refuses it (gh #52).  Older
      # rpmbuilds ignore the macro.
      rpmbuild -bb --quiet --target "$arch" --define "_topdir $stage/rpm" --define "_rpmformat 4" "$stage/nucleus.spec" >/dev/null
      mv "$stage/rpm/RPMS/$arch/$file" "$out/"
      echo "$out/$file"
      if [ -n "$selinux" ]; then
        mv "$stage/rpm/RPMS/noarch/nucleus-selinux-$version-1.noarch.rpm" "$out/"
        echo "$out/nucleus-selinux-$version-1.noarch.rpm"
      fi
      rm -rf "$stage"; continue ;;
    odbc)
      case "$target" in *-windows-*) os=windows ;; *-apple-*) os=macos ;; *) os=linux ;; esac
      top="nucleus-odbc-$version"
      mkdir -p "$stage/$top/bin"
      cp "$tdir/$target/release/nucleus-odbc${exe#nucleus}" "$stage/$top/bin/"
      cp "$root/packaging/odbc/nucleus-odbc.conf" "$root/LICENSE" "$root/COPYRIGHT" \
        "$root/THIRD_PARTY.md" "$root/AUTHORS" "$stage/$top/"
      cp "$root/editions/odbc/README.md" "$crates" "$stage/$top/"
      if [ $os = windows ]; then
        if LC_ALL=C grep -a -q -i -E "(vcruntime|msvcp)[0-9_]*\.dll" "$stage/$top/bin/nucleus-odbc.exe"; then
          echo "package.sh: nucleus-odbc.exe imports the Visual C++ runtime" >&2; exit 1
        fi
        file="$top-windows-$arch.zip"
        (cd "$stage" && powershell -NoProfile -Command "Compress-Archive -Path '$top' -DestinationPath '$file'")
        mv "$stage/$file" "$out/"
      else
        all_readable "$stage/$top"
        file="$top-$os-$arch.tar.gz"
        tar -C "$stage" -czf "$out/$file" "$top"
      fi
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
    all_readable "$stage/$name"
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
rm -r "$cratesdir"
