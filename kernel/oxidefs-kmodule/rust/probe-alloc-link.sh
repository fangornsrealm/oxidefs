#!/bin/sh
# Link test: compile probe-alloc-link.rs (#[global_allocator] + the two manual
# `___rustc` symbols) to an object, link it against the closure rlibs with `ld`,
# and check that NO `___rustc` symbols remain undefined. Proves the module's
# allocator shims satisfy the whole closure. Scratch — deleted after M2 lands.
#
#   probe-alloc-link.sh <cache-dir> <closure-out-dir>

set -e

CACHE=$(readlink -f "$1")
OUT=$(readlink -f "$2")
RUSTC=${RUSTC:-/usr/bin/rustc}
TARGET="$CACHE/scripts/target.json"
export RUSTC_BOOTSTRAP=1

[ -f "$OUT/liballoc.rlib" ] || { echo "closure missing in $OUT" >&2; exit 2; }
cd "$(dirname "$0")"

KFL="--target=$TARGET --sysroot=/dev/null -L $CACHE/rust/ -L $OUT -L $OUT/host/target/release/deps --crate-type rlib --emit=obj -Zunstable-options -Cpanic=abort -Cembed-bitcode=n -Ccodegen-units=1 -Crelocation-model=static -Ccode-model=kernel -Cno-redzone=y -O"

EXT="--extern alloc=$OUT/liballoc.rlib"
EXT="$EXT --extern oxidefs_core=$OUT/liboxidefs_core.rlib"
EXT="$EXT --extern oxidefs_kernel=$OUT/liboxidefs_kernel.rlib"
EXT="$EXT --extern oxidefs_zfs=$OUT/liboxidefs_zfs.rlib"
EXT="$EXT --extern oxidefs_kmod_adapter=$OUT/liboxidefs_kmod_adapter.rlib"

OBJ=/tmp/probe-alloc-link.o
echo "== rustc: probe-alloc-link.rs -> $OBJ =="
"$RUSTC" --edition=2021 $KFL $EXT probe-alloc-link.rs -o "$OBJ"

echo
echo "== ld: link object + closure rlibs into a shared object (allow other undefs) =="
RLIBS=$(ls "$OUT"/lib*.rlib)
ld -shared --allow-shlib-undefined "$OBJ" $RLIBS -o /tmp/probe-alloc-link.so 2>/tmp/ld.err || true
grep -c "undefined reference to.*___rustc\|undefined symbol.*___rustc" /tmp/ld.err >/dev/null 2>&1 && { echo "  LD reported ___rustc undefined refs:"; grep "___rustc" /tmp/ld.err | head; } || echo "  (no ___rustc undefined refs reported by ld)"

echo
echo "== nm: remaining UNDEFINED ___rustc symbols (want: none) =="
nm -u /tmp/probe-alloc-link.so 2>/dev/null | grep -Ei '___rustc' || echo "  (none — all ___rustc symbols resolved)"
echo
echo "== nm: DEFINED ___rustc symbols =="
nm /tmp/probe-alloc-link.so 2>/dev/null | grep -Ei '___rustc' | grep -vE ' +U ' | sort -u || true
