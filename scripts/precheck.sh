#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# What CI would find on the platforms this machine does not run, found
# before a push: most of CI's failures were code that builds here and not
# there — `std::os::unix` outside `cfg(unix)` (Windows, WASI), a C
# `unsigned long` taken for 64 bits (Windows, 32-bit Linux), a warning
# only another platform's `cfg` shows (CI builds with `-D warnings`).
#
#   scripts/precheck.sh            # format, lints, every target checked, and
#                                  # the wasm job's tests under Node's WASI (~5 min)
#   scripts/precheck.sh --quick    # without the wasm tests (~30 s once built)
#
# The wasm tests run because some failures only show running there: a
# test that starts a thread (WASI has none) builds and aborts.  Their
# build (target/wasm32-wasip1/debug, 25 GB and more) is removed after
# them — a full disk stopped the run before (KEEP_WASM=1 keeps it).
#
# Checked, as CI builds them (`RUSTFLAGS=-D warnings`, tests included):
# x86_64-pc-windows-msvc and i686-unknown-linux-musl (the workspace),
# wasm32-wasip1, aarch64-linux-android and aarch64-apple-ios (the crates
# their jobs test, and the embedded edition).  Nothing is linked or run
# there but the wasm tests.
#
# Needs: the targets (`rustup target add …`, listed when missing); LLVM's
# clang, llvm-ar and llvm-lib (macOS: `brew install llvm`; LLVM=<its bin
# directory> elsewhere) for the build script of the tls module's
# cryptography (AWS-LC), whose C is not compiled here (below); Node for the
# wasm tests.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
wasm_tests=1
for a in "$@"; do
  case "$a" in
    --quick) wasm_tests=0 ;;
    -h|--help) sed -n '2,26p' "$0"; exit 0 ;;
    *) echo "precheck: unknown argument $a" >&2; exit 2 ;;
  esac
done

llvm=${LLVM:-}
if [ -z "$llvm" ]; then
  for d in /opt/homebrew/opt/llvm/bin /usr/local/opt/llvm/bin /usr/lib/llvm-19/bin /usr/lib/llvm-18/bin; do
    [ -x "$d/clang" ] && llvm=$d && break
  done
fi
[ -n "$llvm" ] || { echo "precheck: LLVM's clang not found (brew install llvm, or LLVM=<bin dir>)" >&2; exit 1; }

targets=(x86_64-pc-windows-msvc i686-unknown-linux-musl wasm32-wasip1 aarch64-linux-android aarch64-apple-ios)
installed=$(rustup target list --installed)
missing=()
for t in "${targets[@]}"; do
  grep -qx "$t" <<<"$installed" || missing+=("$t")
done
if [ ${#missing[@]} -gt 0 ]; then
  echo "precheck: rustup target add ${missing[*]}" >&2
  exit 1
fi

# `cargo check` runs AWS-LC's build script (the tls module), which compiles
# its C.  Nothing is linked, and no SDK for these targets is at hand: a
# compiler that answers what the script asks of it (which one it is) and
# makes an empty object of each file.  The C itself CI compiles.
stub=$root/target/precheck/stub
mkdir -p "$stub"
printf 'typedef int nothing;\n' >"$stub/empty.c"
cat >"$stub/cc" <<'STUB'
#!/bin/sh
# $STUB_CLANG, but every object it makes is empty (scripts/precheck.sh).
out= prev= compile= target=
for a in "$@"; do
  case "$prev" in -o) out=$a ;; esac
  case "$a" in
    -E|--version|-version|-dumpmachine) exec "$STUB_CLANG" "$@" ;;
    -c|/c) compile=1 ;;
    --target=*) target=$a ;;
    -Fo?*|/Fo?*) out=${a#?Fo} ;;
  esac
  prev=$a
done
[ -n "$compile" ] || exec "$STUB_CLANG" "$@"
if [ -z "$out" ]; then
  for a in "$@"; do case "$a" in *.c|*.S) out=$(basename "${a%.*}").o ;; esac; done
fi
exec "$STUB_CLANG" $target -c -o "$out" "$(dirname "$0")/empty.c"
STUB
chmod +x "$stub/cc"
export STUB_CLANG=$llvm/clang
for t in x86_64-pc-windows-msvc i686-unknown-linux-musl aarch64-linux-android aarch64-apple-ios; do
  v=$(tr '-' '_' <<<"$t")
  export "CC_$v=$stub/cc" "AR_$v=$llvm/llvm-ar" "CFLAGS_$v=--target=$t"
done
export AR_x86_64_pc_windows_msvc=$llvm/llvm-lib

failed=()
step() {
  local name=$1
  shift
  printf '== %s\n' "$name"
  if ! "$@"; then
    failed+=("$name")
  fi
}

step "format" cargo fmt --all --check
step "format (fuzz)" cargo fmt --manifest-path fuzz/Cargo.toml --check
step "lints (this machine)" cargo clippy --locked --workspace --all-targets -- -D warnings
step "module boundaries" python3 scripts/check-boundaries.py
step "provenance" python3 scripts/provenance.py check
step "versions" python3 scripts/compat.py check
step "compatibility matrix" python3 scripts/compat.py docs --check docs/compatibility.md
step "cla" python3 scripts/cla.py selftest
# Known vulnerabilities (the parts whose tools are here; CI: all of them).
step "advisories" bash scripts/advisories.sh
export RUSTFLAGS="-D warnings"
step "x86_64-pc-windows-msvc" cargo check --locked --workspace --all-targets --target x86_64-pc-windows-msvc
step "i686-unknown-linux-musl" cargo check --locked --workspace --all-targets --target i686-unknown-linux-musl
step "wasm32-wasip1" cargo check --locked --all-targets --target wasm32-wasip1 \
  -p nucleus-platform -p nucleus-storage -p nucleus-txn -p nucleus-kv -p nucleus-sql
for t in aarch64-linux-android aarch64-apple-ios; do
  step "$t" cargo check --locked --all-targets --target "$t" -p nucleus-platform \
    -p nucleus-storage -p nucleus-txn -p nucleus-kv -p nucleus-sql -p nucleus-embedded
done
if [ $wasm_tests = 1 ]; then
  export CARGO_TARGET_WASM32_WASIP1_RUNNER="node $root/scripts/wasi-run.mjs"
  step "wasm32-wasip1 tests" cargo test --locked --target wasm32-wasip1 \
    -p nucleus-platform -p nucleus-storage -p nucleus-txn -p nucleus-kv -p nucleus-sql
  if [ "${KEEP_WASM:-0}" != 1 ] && [ -d "$root/target/wasm32-wasip1/debug" ]; then
    rm -r "$root/target/wasm32-wasip1/debug"
    echo "precheck: removed target/wasm32-wasip1/debug (KEEP_WASM=1 keeps it)"
  fi
fi

if [ ${#failed[@]} -gt 0 ]; then
  printf 'precheck: failed: %s\n' "${failed[@]}" >&2
  exit 1
fi
echo "precheck: all passed"
