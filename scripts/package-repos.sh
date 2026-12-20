#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# nucleus's apt and dnf repositories (PLAN.md §M28 D5): the release's
# .deb and .rpm packages added to a repository tree — the one published
# on GitHub Pages (davidsarosi92/nucleus-packages) — its indexes
# rebuilt and signed with the release key:
#
#   apt/   pool/main/*.deb, dists/stable/{InRelease,Release,Release.gpg},
#          dists/stable/main/binary-{amd64,arm64,i386}/Packages(.gz)
#   rpm/   <basearch>/*.rpm (each signed) and repodata/ (repomd.xml.asc);
#          the noarch ones (nucleus-selinux) in every architecture's
#   nucleus.asc        the public key
#   nucleus.sources    apt's source (deb822), signed by nucleus.asc
#   nucleus.pref       apt's pin: nucleus from this repository, not the
#                      distribution's package of that name (Debian 14 and
#                      Ubuntu 26.04 have a periodic table, versions 3-3
#                      and 2-1, which apt would take over 0.x)
#   nucleus.repo       dnf's
#   index.html         how to use them
#
# The newest five versions are kept.  On Linux, with apt-ftparchive
# (apt-utils), createrepo_c, rpmsign and gpg:
#
#   scripts/package-repos.sh <dist dir> <repository tree> <base URL>
#
# with NUCLEUS_GPG_KEY (the key's id, in gpg's keyring) and
# NUCLEUS_GPG_PASSPHRASE_FILE (its passphrase).
set -euo pipefail

dist=${1:?usage: scripts/package-repos.sh <dist> <tree> <base URL>}
tree=${2:?usage: scripts/package-repos.sh <dist> <tree> <base URL>}
base=${3:?usage: scripts/package-repos.sh <dist> <tree> <base URL>}
base=${base%/}
key=${NUCLEUS_GPG_KEY:?NUCLEUS_GPG_KEY: the id of the signing key}
pass=${NUCLEUS_GPG_PASSPHRASE_FILE:?NUCLEUS_GPG_PASSPHRASE_FILE: its passphrase}
keep=5
gpg_() { gpg --batch --yes --pinentry-mode loopback --passphrase-file "$pass" --local-user "$key" "$@"; }

shopt -s nullglob
debs=("$dist"/*.deb)
rpms=("$dist"/*.rpm)
[ ${#debs[@]} -gt 0 ] || [ ${#rpms[@]} -gt 0 ] || { echo "package-repos: no .deb or .rpm in $dist" >&2; exit 1; }

# The newest $keep versions of <dir>'s files (<name><sep><version><rest>).
prune() { # <dir> <sed expression giving a file's version>
  local dir=$1 expr=$2 old v f
  old=$(for f in "$dir"/*; do basename "$f"; done | sed -n "$expr" | sort -uV | head -n "-$keep")
  for v in $old; do
    for f in "$dir"/*"$v"*; do rm "$f"; done
  done
}

# apt.
mkdir -p "$tree/apt/pool/main"
for f in "${debs[@]}"; do cp "$f" "$tree/apt/pool/main/"; done
prune "$tree/apt/pool/main" 's/^nucleus_\([^_]*\)_.*\.deb$/\1/p'
(
  cd "$tree/apt"
  if [ -d dists ]; then rm -r dists; fi
  for arch in amd64 arm64 i386; do
    d=dists/stable/main/binary-$arch
    mkdir -p "$d"
    apt-ftparchive --arch "$arch" packages pool > "$d/Packages"
    gzip -9kn "$d/Packages"
  done
  apt-ftparchive \
    -o APT::FTPArchive::Release::Origin=nucleus \
    -o APT::FTPArchive::Release::Label=nucleus \
    -o APT::FTPArchive::Release::Suite=stable \
    -o APT::FTPArchive::Release::Codename=stable \
    -o "APT::FTPArchive::Release::Architectures=amd64 arm64 i386" \
    -o APT::FTPArchive::Release::Components=main \
    release dists/stable > Release.tmp
  mv Release.tmp dists/stable/Release
  gpg_ --clearsign -o dists/stable/InRelease dists/stable/Release
  gpg_ --armor --detach-sign -o dists/stable/Release.gpg dists/stable/Release
)

# dnf: each package signed, then each architecture's metadata.  A noarch
# package (nucleus-selinux) goes into every architecture's directory, the
# new ones and those of earlier releases: dnf reads only $basearch's.
sign_args=(--define "_gpg_name $key"
           --define "_gpg_sign_cmd_extra_args --batch --pinentry-mode loopback --passphrase-file $pass")
noarch=()
for f in "${rpms[@]}"; do
  arch=$(rpm -qp --qf '%{ARCH}' "$f" 2>/dev/null)
  case $arch in i?86) arch=i386 ;; noarch) noarch+=("$f"); continue ;; esac
  mkdir -p "$tree/rpm/$arch"
  cp "$f" "$tree/rpm/$arch/"
  rpmsign --addsign "${sign_args[@]}" "$tree/rpm/$arch/$(basename "$f")" >/dev/null
done
for f in "${noarch[@]}"; do
  for d in "$tree"/rpm/*/; do
    cp "$f" "$d"
    rpmsign --addsign "${sign_args[@]}" "$d/$(basename "$f")" >/dev/null
  done
done
for d in "$tree"/rpm/*/; do
  # A version's packages, nucleus's and nucleus-selinux's, pruned together.
  prune "$d" 's/^nucleus\(-selinux\)\{0,1\}-\([0-9][^-]*\)-1\.[^.]*\.rpm$/\2/p'
  if [ -d "$d/repodata" ]; then rm -r "$d/repodata"; fi
  createrepo_c --quiet --general-compress-type=gz "$d"
  gpg_ --armor --detach-sign -o "$d/repodata/repomd.xml.asc" "$d/repodata/repomd.xml"
done

# The key, the sources, the page.
gpg --batch --armor --export "$key" > "$tree/nucleus.asc"
cat > "$tree/nucleus.sources" <<EOF
Types: deb
URIs: $base/apt
Suites: stable
Components: main
Signed-By: /etc/apt/keyrings/nucleus.asc
EOF
cat > "$tree/nucleus.pref" <<EOF
Explanation: nucleus, the database, from its own repository (its Release's
Explanation: Origin is nucleus), not the distribution's package of the same
Explanation: name: from Debian 14 and Ubuntu 26.04 on, a periodic table.
Package: nucleus
Pin: release o=nucleus
Pin-Priority: 1001
EOF
cat > "$tree/nucleus.repo" <<EOF
[nucleus]
name=nucleus
baseurl=$base/rpm/\$basearch
enabled=1
gpgcheck=1
repo_gpgcheck=1
gpgkey=$base/nucleus.asc
EOF
fpr=$(gpg --batch --with-colons --fingerprint "$key" | awk -F: '/^fpr/{print $10; exit}')
# The newest version: its Windows and macOS installers linked (they stay
# in the GitHub release, beside its sums: winget and Homebrew read them
# there too).
version=$(find "$tree/apt/pool/main" -name 'nucleus_*.deb' | sed -n 's|.*/nucleus_\([^_]*\)_.*|\1|p' | sort -uV | tail -1)
dl="https://github.com/davidsarosi92/nucleus/releases/download/v$version"
cat > "$tree/index.html" <<EOF
<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>nucleus packages</title>
<style>body{font-family:system-ui,sans-serif;max-width:46rem;margin:2rem auto;padding:0 1rem;line-height:1.5}pre{background:#f4f4f4;padding:.8rem;overflow:auto}</style>
</head><body>
<h1>Installing nucleus</h1>
<p>The packages of <a href="https://github.com/davidsarosi92/nucleus">nucleus</a>'s releases (x86_64, aarch64, i686; any distribution: the programs are static). Installing them also installs nucleus as the machine's service (<code>NUCLEUS_SERVICE=no</code> skips it).</p>
<h2>Windows, macOS</h2>
<p>nucleus $version's installers, from its <a href="https://github.com/davidsarosi92/nucleus/releases/tag/v$version">release</a> (checksums in its <code>SHA256SUMS</code>):</p>
<ul>
<li>Windows: <a href="$dl/nucleus-$version-windows-x86_64.msi">nucleus-$version-windows-x86_64.msi</a></li>
<li>macOS, Apple silicon: <a href="$dl/nucleus-$version-macos-aarch64.pkg">nucleus-$version-macos-aarch64.pkg</a></li>
<li>macOS, Intel: <a href="$dl/nucleus-$version-macos-x86_64.pkg">nucleus-$version-macos-x86_64.pkg</a></li>
</ul>
<h2>Debian, Ubuntu</h2>
<pre>sudo install -d /etc/apt/keyrings
sudo curl -fsSLo /etc/apt/keyrings/nucleus.asc $base/nucleus.asc
sudo curl -fsSLo /etc/apt/sources.list.d/nucleus.sources $base/nucleus.sources
sudo curl -fsSLo /etc/apt/preferences.d/nucleus.pref $base/nucleus.pref
sudo apt update &amp;&amp; sudo apt install nucleus</pre>
<h2>Fedora, RHEL</h2>
<pre>sudo curl -fsSLo /etc/yum.repos.d/nucleus.repo $base/nucleus.repo
sudo dnf install nucleus</pre>
<p>Signed by the key <code>$fpr</code> (<a href="nucleus.asc">nucleus.asc</a>).</p>
</body></html>
EOF
touch "$tree/.nojekyll"
echo "package-repos: $tree ($(find "$tree/apt/pool" -name '*.deb' | wc -l | tr -d ' ') .deb, $(find "$tree/rpm" -name '*.rpm' | wc -l | tr -d ' ') .rpm)"
