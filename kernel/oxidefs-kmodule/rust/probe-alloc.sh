#!/bin/sh
# Compile probe-alloc.rs (a minimal `#[global_allocator]` + one `Vec::push`)
# with the module's exact codegen flag set, then dump the object's `___rustc`
# symbols (defined AND undefined) so we know exactly which compiler shims the
# module binary must define. Scratch — deleted after M2 lands.
#
#   probe-alloc.sh <cache-dir> <closure-out-dir>

set -e

CACHE=$(readlink -f "$1")
OUT=$(readlink -f "$2")
RUSTC=${RUSTC:-/usr/bin/rustc}
TARGET="$CACHE/scripts/target.json"
# The distro rustc is stable; the kernel's build enables nightly `-Z` flags
# (and `no_core`) via RUSTC_BOOTSTRAP. Mirror that for the probe.
export RUSTC_BOOTSTRAP=1

[ -f "$OUT/liballoc.rlib" ] || { echo "closure missing in $OUT (run build-libs.sh first)" >&2; exit 2; }

cd "$(dirname "$0")"

KFL="--target=$TARGET --sysroot=/dev/null -L $CACHE/rust/ -L $OUT -L $OUT/host/target/release/deps --crate-type rlib -Zunstable-options -Cpanic=abort -Cembed-bitcode=n -Ccodegen-units=1 -Crelocation-model=static -Ccode-model=kernel -Cno-redzone=y -O"
EXT="--extern alloc=$OUT/liballoc.rlib"

OBJ="$(mktemp -d)/probe-alloc.o"
echo "== rustc (probe-alloc.rs -> object) =="
"$RUSTC" --edition=2021 \
    $KFL \
    $EXT \
    --emit=obj -o "$OBJ" probe-alloc.rs

echo
echo "== nm: all ___rustc symbols (T=defined, U=undefined, w/W=weak) =="
nm "$OBJ" | grep -Ei 'rustc|alloc|dealloc|realloc' | sort || true
echo
echo "== nm: UNDEFINED only (U) ___rustc / alloc shims the module must define =="
nm -u "$OBJ" | grep -Ei 'rustc|alloc|dealloc|realloc' | sort || true
