#!/usr/bin/env bash
# Real-adapter regression harness for the X86 soft-float memcpy
# mis-lowering (see README.md). Unlike run.sh (7-line clang repro), this
# compiles the ACTUAL kernel adapter crate
# (crates/oxidefs-kmod-adapter) against the real kernel target with each
# flag variant, then scans the .o with scan.py for the two bug signatures
# (stride-2 byte-move runs, SSE instructions).
#
# Gate: the shipped configuration (kernel +soft-float, -sse,-sse2) must
# scan CLEAN at both -O0 and -O — that is the invariant this repo depends
# on (rust/build-libs.sh $KFL and Makefile NO_SSE_RUSTFLAGS).
# The plain +soft-float variants (o0, o3) and the old workaround (o3_tf)
# are informational: on a vulnerable toolchain (rustc 1.98.1 / LLVM 22.1.8)
# they reproduce the mis-lowering (proving the workaround is needed — and,
# for o3_tf, its own SSE bug); on a fixed toolchain they come out clean,
# which means the upstream bug is gone and the -sse,-sse2 workaround may
# be dropped.
#
# Requirements: kernel build tree + closure rlibs (make oxlibs first),
# the kernel-pinned rustc 1.98.1 at /usr/bin/rustc, python3, objdump.
# Usage: bash check_adapter.sh [kernel-tree]     (default: 6.18.50-1-lts)
#
# Compiles the adapter once per variant (~1 min each); artifacts go to a
# temp dir and are deleted on exit. Exits 0 iff both gate variants clean.
set -u
DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd "$DIR/../../.." && pwd)
TREE=${1:-6.18.50-1-lts}
CACHE=$ROOT/kernel/build-$TREE
OUT=$ROOT/kernel/oxidefs-kmodule/rust/oxlibs-build-$TREE
RUSTC=${RUSTC:-/usr/bin/rustc}
export RUSTC_BOOTSTRAP=1
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

[ -f "$CACHE/scripts/target.json" ] || { echo "missing kernel target: $CACHE/scripts/target.json"; exit 2; }
[ -f "$OUT/liboxidefs_zfs.rlib" ] || { echo "missing closure rlibs: $OUT (run 'make oxlibs' first)"; exit 2; }

KBASE="--edition=2021 --crate-name oxidefs_kmod_adapter --target=$CACHE/scripts/target.json --sysroot=/dev/null -L $CACHE/rust/ -L $OUT --crate-type rlib -Zunstable-options -Cpanic=abort -Cembed-bitcode=n -Ccodegen-units=1 -Crelocation-model=static -Ccode-model=kernel -Cno-redzone=y"
KEXT="--extern core=$CACHE/rust/libcore.rmeta --extern alloc=$OUT/liballoc.rlib --extern log=$OUT/liblog.rlib --extern oxidefs_core=$OUT/liboxidefs_core.rlib --extern oxidefs_kernel=$OUT/liboxidefs_kernel.rlib --extern oxidefs_nvpair=$OUT/liboxidefs_nvpair.rlib --extern oxidefs_zfs=$OUT/liboxidefs_zfs.rlib -L $OUT/host/target/release/deps --cfg feature=\"no_std\""

variant() { # $1 = name, rest = flags; prints "name  CLEAN|<signature summary>"
  local name=$1; shift
  local obj=$WORK/fix_$name.o
  rm -f "$obj"
  # shellcheck disable=SC2086
  "$RUSTC" $KBASE "$@" $KEXT --emit=obj -o "$obj" \
    "$ROOT/crates/oxidefs-kmod-adapter/src/lib.rs" 2>"$WORK/fix_$name.log" \
    || { printf '%-28s COMPILE FAIL\n' "$name"; head -5 "$WORK/fix_$name.log"; return 0; }
  local warn
  warn=$(grep -c warning "$WORK/fix_$name.log" 2>/dev/null || true)
  if python3 "$DIR/scan.py" "$obj" >"$WORK/fix_$name.scan" 2>&1; then
    printf '%-28s warns=%s  CLEAN\n' "$name" "$warn"
  else
    printf '%-28s warns=%s  %s\n' "$name" "$warn" "$(tail -1 "$WORK/fix_$name.scan")"
  fi
}

echo "== real adapter, kernel target '$TREE' (rustc $($RUSTC --version | sed 's/rustc //')) =="
variant o0        -C opt-level=0
variant o3        -O
variant o3_tf     -O -C target-feature=-soft-float
variant o0_nosse  -C opt-level=0 -C target-feature=-sse,-sse2
variant o3_nosse  -O -C target-feature=-sse,-sse2

echo
echo "== verdict =="
rc=0
for v in o0_nosse o3_nosse; do
  if [ -f "$WORK/fix_$v.o" ] && python3 "$DIR/scan.py" "$WORK/fix_$v.o" >/dev/null 2>&1; then
    echo "GATE PASS: $v (shipped config) clean"
  else
    echo "GATE FAIL: $v (shipped config) is NOT clean — the bug is back; do not ship"
    rc=1
  fi
done
for v in o0 o3 o3_tf; do
  if [ -f "$WORK/fix_$v.o" ] && python3 "$DIR/scan.py" "$WORK/fix_$v.o" >/dev/null 2>&1; then
    echo "info: $v (vulnerable/old config) clean — upstream bug no longer in this toolchain; the -sse,-sse2 workaround may be dropped"
  elif [ -f "$WORK/fix_$v.o" ]; then
    echo "info: $v (vulnerable/old config) still buggy — the workaround is required"
  fi
done
exit $rc
