#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# Builds the embedded engine as the Dart package's build hook bundles it
# (PLAN.md §M14.36 DF3): one shared library per target, exporting nucleus's
# C API (nce_*, editions/embedded/include/nucleus_embedded.h) and nothing
# else, into target/dart-engines/ named as the hook downloads them:
#
#   nucleus_embedded-<version>-<target>.<so|dylib|dll>
#
#   scripts/dart-engines.sh macos-arm64 ios-arm64 ios-arm64-simulator ...
#
# Apple's libraries get room in their headers for a longer install name
# (-headerpad_max_install_names): Dart's bundling rewrites it to where
# it puts them.
#
# Targets: android-arm64 android-arm android-x64, ios-arm64
# ios-arm64-simulator ios-x64-simulator, macos-arm64 macos-x64, linux-x64
# linux-arm64, windows-x64.  Phones get the engine without the model
# modules (as the Swift and Android editions do); desktops get it whole.
# Android needs the NDK (ANDROID_NDK_HOME, or the SDK's newest), iOS
# Xcode, each target its Rust target (rustup target add …).  The sums go to
# target/dart-engines/SHA256SUMS.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
out=target/dart-engines
mkdir -p "$out"
[ $# -gt 0 ] || { echo "usage: scripts/dart-engines.sh <target>..."; exit 2; }

# Whole-program optimization, one codegen unit, as for the other mobile
# builds.
lto=(--config profile.release.lto=true --config profile.release.codegen-units=1)
symbols=$(sed -n 's/^[^(]*[ *]\(nce_[a-z_]*\)(.*/\1/p' editions/embedded/include/nucleus_embedded.h | sort -u)

staticlib() { # <rust target>
  cargo rustc -q --release --locked --target "$1" --target-dir target/mobile \
    -p nucleus-embedded --no-default-features --crate-type staticlib "${lto[@]}"
}

cdylib() { # <rust target> [rustc args...]
  local t=$1
  shift
  cargo rustc -q --release --locked --target "$t" --target-dir target/dart-desktop \
    -p nucleus-embedded --crate-type cdylib "${lto[@]}" -- "$@"
}

android() { # <abi's rust target> <clang prefix> <name>
  local sdk=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/Library/Android/sdk}}
  local ndk=${ANDROID_NDK_HOME:-$(ls -d "$sdk"/ndk/* 2>/dev/null | sort -V | tail -1)}
  [ -d "$ndk" ] || { echo "no NDK: set ANDROID_NDK_HOME"; exit 1; }
  local bin
  bin=$(ls -d "$ndk"/toolchains/llvm/prebuilt/*/bin | head -1)
  staticlib "$1"
  local map="$out/android.map"
  { printf '{ global: '; for s in $symbols; do printf '%s; ' "$s"; done; printf 'local: *; };\n'; } >"$map"
  # API 26, as the Android library; 16 KB pages for Android 15's devices.
  "$bin/${2}26-clang" -shared -o "$out/$3" -Wl,--whole-archive "target/mobile/$1/release/libnucleus_embedded.a" \
    -Wl,--no-whole-archive -llog -ldl -lm -Wl,--gc-sections -Wl,--version-script="$map" \
    -Wl,-z,max-page-size=16384 -Wl,-soname,libnucleus_embedded.so
  "$bin/llvm-strip" --strip-unneeded "$out/$3"
}

ios() { # <rust target> <sdk> <clang target> <name>
  staticlib "$1"
  local list="$out/apple.exports"
  for s in $symbols; do echo "_$s"; done >"$list"
  xcrun --sdk "$2" clang -dynamiclib -target "$3" -Os -o "$out/$4" \
    -Wl,-force_load,"target/mobile/$1/release/libnucleus_embedded.a" -Wl,-dead_strip \
    -exported_symbols_list "$list" -install_name @rpath/libnucleus_embedded.dylib -headerpad_max_install_names -liconv \
    -framework Security -framework CoreFoundation
  strip -x "$out/$4"
}

for t in "$@"; do
  name=nucleus_embedded-$version-$t
  case $t in
    android-arm64) android aarch64-linux-android aarch64-linux-android "$name.so" ;;
    android-arm) android armv7-linux-androideabi armv7a-linux-androideabi "$name.so" ;;
    android-x64) android x86_64-linux-android x86_64-linux-android "$name.so" ;;
    ios-arm64) ios aarch64-apple-ios iphoneos arm64-apple-ios13.0 "$name.dylib" ;;
    ios-arm64-simulator) ios aarch64-apple-ios-sim iphonesimulator arm64-apple-ios13.0-simulator "$name.dylib" ;;
    ios-x64-simulator) ios x86_64-apple-ios iphonesimulator x86_64-apple-ios13.0-simulator "$name.dylib" ;;
    macos-arm64 | macos-x64)
      rt=$([ "$t" = macos-arm64 ] && echo aarch64-apple-darwin || echo x86_64-apple-darwin)
      cdylib "$rt" -C link-arg=-Wl,-install_name,@rpath/libnucleus_embedded.dylib -C link-arg=-Wl,-headerpad_max_install_names
      cp "target/dart-desktop/$rt/release/libnucleus_embedded.dylib" "$out/$name.dylib" ;;
    linux-x64 | linux-arm64)
      rt=$([ "$t" = linux-x64 ] && echo x86_64-unknown-linux-gnu || echo aarch64-unknown-linux-gnu)
      cdylib "$rt" -C link-arg=-Wl,-soname,libnucleus_embedded.so
      cp "target/dart-desktop/$rt/release/libnucleus_embedded.so" "$out/$name.so" ;;
    windows-x64)
      cdylib x86_64-pc-windows-msvc
      cp target/dart-desktop/x86_64-pc-windows-msvc/release/nucleus_embedded.dll "$out/$name.dll"
      # The C runtime linked in (.cargo/config.toml): an app needs no
      # Visual C++ runtime beside it.
      if LC_ALL=C grep -a -q -i -E "(vcruntime|msvcp)[0-9_]*\.dll" "$out/$name.dll"; then
        echo "dart-engines.sh: $name.dll imports the Visual C++ runtime" >&2; exit 1
      fi ;;
    *) echo "unknown target $t"; exit 2 ;;
  esac
  echo "$out/$name.* : $(wc -c <"$(ls "$out/$name".*)") bytes"
done
(cd "$out" && for f in nucleus_embedded-*; do
  [ -f "$f" ] && echo "$(shasum -a 256 "$f" | cut -d' ' -f1)  $f"
done) >"$out/SHA256SUMS"
cat "$out/SHA256SUMS"
