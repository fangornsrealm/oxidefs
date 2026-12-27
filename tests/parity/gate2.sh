#!/usr/bin/env bash
# K2 gate-2 — structural label parity (PLAN_integration_test_harness.md §3;
# the "binary-compatibility check 3" gate).
#
# Creates the *same-named* single-vdev pool twice — once on live OpenZFS
# (the C oracle), once on the OxideFS K2 SPA engine — each over its own
# identically-sized file vdev, then runs `label_compare.py` over the two
# images.  The comparator asserts field-for-field equality of the four
# label sets (config nvlist + best uberblock per label) after masking the
# inherently per-pool / volatile fields (GUIDs, path, txg counters,
# metaslab-array object id, uberblock rootbp).
#
# Both pools must share a name: `label_compare.py` does *not* mask
# `name`, and C + Rust keep their pools in separate name spaces (kernel
# pool table vs the `$OFS_ROOT` SPA registry), so the collision is safe.
#
# Root is required for the zfs (C oracle) backend; the K2 SPA engine side
# needs no root but does require `$OFS_ROOT`.  Exit 0 on label parity,
# non-zero on any red.  Cleanup (both pools + both vdev images) is trapped
# to EXIT so every path tears down.
set -u

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
RESULTS="$HERE/results"
WORK="$RESULTS/work"
POOL="${G2POOL:-g2parity}"
SIZE="${G2SIZE:-64M}"
mkdir -p "$WORK"

C_IMG="$WORK/g2zfs.img"
R_IMG="$WORK/g2oxide.img"
OFS_ROOT="$WORK/g2-ofs-root"

# ── root (the zfs/C backend) ─────────────────────────────────────────────
if [ "$(id -u)" -eq 0 ]; then
    SUDO=()
else
    SUDO_BIN="$(command -v sudo 2>/dev/null || command -v doas 2>/dev/null || true)"
    [ -n "$SUDO_BIN" ] || { printf 'root required for the zfs (C oracle) backend (no sudo/doas)\n' >&2; exit 1; }
    SUDO=("$SUDO_BIN")
    if [ -z "$(command -v sudo 2>/dev/null)" ] && [ -n "$(command -v doas 2>/dev/null)" ]; then
        _shim="${TMPDIR:-/tmp}/oxlc-sudoshim-$$"; mkdir -p "$_shim"
        printf '#!/bin/sh\nexec doas "$@"\n' > "$_shim/sudo"; chmod +x "$_shim/sudo"
        PATH="$_shim:$PATH"; export PATH
    fi
fi

# ── binaries ─────────────────────────────────────────────────────────────
BIN="$ROOT/target/debug"
if [ ! -x "$BIN/opool" ]; then
    printf 'building opool ...\n'
    (cd "$ROOT" && cargo build -p opool) || exit 1
fi

# SIZE (e.g. 64M / 8G / raw bytes) → MiB count for `dd`.
case "$SIZE" in
    *K*) MB=$(( ${SIZE%K} / 1024 )) ;;
    *M*) MB=$(( ${SIZE%M} )) ;;
    *G*) MB=$(( ${SIZE%G} * 1024 )) ;;
    *)   MB=$(( SIZE / 1048576 )) ;;
esac
[ "$MB" -ge 1 ] || { printf 'G2SIZE must be >= 1M (got %s)\n' "$SIZE" >&2; exit 2; }

teardown() {
    "${SUDO[@]}" zpool destroy "$POOL" 2>/dev/null || true
    OFS_ROOT="$OFS_ROOT" "$BIN/opool" destroy -f "$POOL" 2>/dev/null || true
    rm -f "$C_IMG" "$R_IMG"
    rm -rf "$OFS_ROOT"
}
trap teardown EXIT
teardown   # clear stale state from any prior (possibly crashed) run

printf '== K2 gate-2: structural label parity ==\n'
printf '   pool=%s  vdev=%s  (same name, separate name spaces)\n' "$POOL" "$SIZE"

# ── pre-size both vdev files identically (geometry must match) ──────────
dd if=/dev/zero of="$C_IMG" bs=1M count="$MB" status=none
dd if=/dev/zero of="$R_IMG" bs=1M count="$MB" status=none

# ── C (oracle) pool ──────────────────────────────────────────────────────
if ! "${SUDO[@]}" zpool create "$POOL" "$C_IMG"; then
    printf 'FAIL: zpool create %s (C oracle)\n' "$POOL" >&2
    exit 1
fi
printf '  ok    zpool create %s (C oracle)\n' "$POOL"

# ── K2 SPA engine pool (same name, same size, explicit file vdev) ───────
if ! OFS_ROOT="$OFS_ROOT" "$BIN/opool" create "$POOL" "$R_IMG"; then
    printf 'FAIL: opool create %s (K2 SPA engine)\n' "$POOL" >&2
    exit 1
fi
printf '  ok    opool create %s (K2 SPA engine)\n' "$POOL"

# ── structural label compare ─────────────────────────────────────────────
if python3 "$HERE/label_compare.py" "$C_IMG" "$R_IMG"; then
    printf '== K2 gate-2 PASS: labels structurally equal (C oracle vs K2 SPA engine) ==\n'
    exit 0
fi
printf '== K2 gate-2 FAIL: label difference(s) detected ==\n' >&2
exit 1
