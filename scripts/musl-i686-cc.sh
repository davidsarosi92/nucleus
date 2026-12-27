#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# A C compiler for i686-unknown-linux-musl: the machine's gcc with -m32
# (gcc-multilib) and musl's own headers in place of glibc's.  Ubuntu's
# musl-tools has none for 32 bits, and C compiled against glibc's headers
# asks for functions musl does not have (`__isoc23_sscanf`, `__memcpy_chk`)
# and may take a type for another size.  rustc brings musl itself: headers
# are all that is needed.
#
#   scripts/musl-i686-cc.sh <directory>    # installs there, prints the compiler's path
#
# musl's source comes from its own site, checked against the hash below.
set -euo pipefail
version=1.2.5
sha256=a9a118bbe84d8764da0ea0d28b3ab3fae8477fc7e4085d90102b8596fc7c75e4
[ $# = 1 ] || { sed -n '5,16p' "$0" >&2; exit 2; }
mkdir -p "$1"
dir=$(cd "$1" && pwd)
curl -sSfL --retry 5 --retry-all-errors --max-time 120 \
  -o "$dir/musl.tar.gz" "https://musl.libc.org/releases/musl-$version.tar.gz"
echo "$sha256  $dir/musl.tar.gz" | sha256sum -c --quiet - >&2
tar -xzf "$dir/musl.tar.gz" -C "$dir"
make -s -C "$dir/musl-$version" ARCH=i386 prefix="$dir/i386" install-headers >&2
# gcc's own headers (stddef.h, immintrin.h) after musl's, as musl-gcc has them.
cat >"$dir/i686-musl-gcc" <<CC
#!/bin/sh
exec gcc -m32 -nostdinc -isystem "$dir/i386/include" -isystem "$(gcc -print-file-name=include)" "\$@"
CC
chmod +x "$dir/i686-musl-gcc"
echo "$dir/i686-musl-gcc"
