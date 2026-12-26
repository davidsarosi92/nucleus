#!/bin/sh
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only

# Builds the engine for the browser (PLAN.md §M14.23): the embedded edition
# for wasm32-wasip1, without the model modules (a browser calls no
# provider's API with a key in the page, and runs no local model), into
# drivers/js/wasm/nucleus.wasm — made smaller by wasm-opt when it is there.
#
#   rustup target add wasm32-wasip1
#   drivers/js/wasm/build.sh
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../../.." && pwd)
cd "$root"
# Whole-program optimization (LTO, one codegen unit): 16% smaller at the
# same speed.  opt-level s or z would save 0.15-0.2 MB more after brotli
# but run 20-50% slower (PLAN.md §M14.23 step 2).
# The stack in the module's memory (the default is 1 MB): statements run
# on its one thread, as deep as the parser lets through (MAX_NESTING, 500
# here; a native session's thread has 16 MB for 1000), and a WebAssembly
# stack has no guard page to stop an overflow.  In RUSTFLAGS, after what is
# there: a RUSTFLAGS of the environment's (CI's) puts a configuration's
# rustflags out of force, and the stack was 1 MB.
RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-zstack-size=8388608"
export RUSTFLAGS
cargo build --release --locked --target wasm32-wasip1 --target-dir target/wasm \
  -p nucleus-embedded --no-default-features \
  --config profile.release.lto=true --config profile.release.codegen-units=1
out="$here/nucleus.wasm"
if command -v wasm-opt >/dev/null 2>&1; then
  wasm-opt -Oz --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext \
    target/wasm/wasm32-wasip1/release/nucleus_embedded.wasm -o "$out"
else
  cp target/wasm/wasm32-wasip1/release/nucleus_embedded.wasm "$out"
fi
# The third-party notices the engine carries (BSD-3 and Unicode: their
# texts go with every copy), beside its LICENSE in the npm package.
cp "$root/THIRD_PARTY.md" "$root/COPYRIGHT" "$here/"
python3 "$root/scripts/sbom.py" notices "$here/THIRD_PARTY_CRATES.md"
ls -l "$out"
