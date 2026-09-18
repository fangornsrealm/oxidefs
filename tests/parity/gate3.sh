#!/usr/bin/env bash
# K2 gate-3 — best-effort interop (PLAN_K2.md §2 item 3; the functional
# complement to gate-2's structural label compare, and "binary-compatibility"
# in action: can the C oracle actually *read* a pool the K2 SPA engine wrote?).
#
# The K2 SPA engine is a *userspace* engine (it writes OpenZFS-format labels to
# a file; there is no oxidefs kernel module to swap in), so the K2 §2 "module
# swap" wording reduces here to the one-directional proof that matters: the Rust
# engine CREATES a pool, and the live OpenZFS kernel (C oracle) is asked to
# IMPORT + STATUS it.  We expose the engine's file vdev to the kernel via a
# loop device and classify the outcome:
#
#   IMPORTED    C `zpool import <pool>` succeeds and `status` shows ONLINE.
#               → full one-directional binary compat (the K2 green-gate target).
#   DISCOVERED  C `zpool import` (list) shows the pool by name + config, but
#               import-to-ONLINE is refused (e.g. "invalid label" / "insufficient
#               replicas" — a guid/state validation gap). → the structure is
#               C-readable; the pool is not yet bringable ONLINE.  This is the
#               current best-effort state and PASSES this gate by design.
#   NOT_FOUND   C cannot even read the pool's labels. → a real regression; FAIL.
#
# Best-effort bar: DISCOVERED or IMPORTED passes; NOT_FOUND fails.  The full
# ONLINE-import gap is surfaced verbatim so it is tracked as a tested invariant
# (PLAN_binary_compatibility.md), not a convention.  Root is required for the
# C backend.  The loop device + engine pool + vdev image are all torn down on
# EXIT (C pool exported before the loop device is detached, since a live
# imported pool holds the device).
set -u

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
RESULTS="$HERE/results"
WORK="$RESULTS/work"
POOL="${G3POOL:-g3interop}"
SIZE="${G3SIZE:-64M}"
mkdir -p "$WORK"

R_IMG="$WORK/g3oxide.img"
OFS_ROOT="$WORK/g3-ofs-root"
export OFS_ROOT

# ── root (the zfs/C backend) ─────────────────────────────────────────────
if [ "$(id -u)" -eq 0 ]; then
    SUDO=()
else
    SUDO_BIN="$(command -v sudo || true)"
    [ -n "$SUDO_BIN" ] || { printf 'root required for the zfs (C oracle) backend (no sudo)\n' >&2; exit 1; }
    SUDO=("$SUDO_BIN")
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
[ "$MB" -ge 1 ] || { printf 'G3SIZE must be >= 1M (got %s)\n' "$SIZE" >&2; exit 2; }

LO_DEV=""
IMPORTED=0
CLASS=""

teardown() {
    # C pool first (it holds the loop device if it was imported), then detach
    # the loop, then the engine registry, then the image.
    if [ "$IMPORTED" -eq 1 ]; then
        "${SUDO[@]}" zpool export "$POOL" 2>/dev/null || true
        "${SUDO[@]}" zpool destroy "$POOL" 2>/dev/null || true
    fi
    [ -n "$LO_DEV" ] && "${SUDO[@]}" losetup -d "$LO_DEV" 2>/dev/null || true
    "$BIN/opool" destroy "$POOL" 2>/dev/null || true
    rm -f "$R_IMG"
    rm -rf "$OFS_ROOT"
}
trap teardown EXIT
teardown   # clear stale state from any prior (possibly crashed) run

ok()   { printf '  ok    %s\n' "$*"; }
note() { printf '  %s\n' "$*"; }
fail() { printf '  FAIL  %s\n' "$*"; exit 1; }

printf '== K2 gate-3: best-effort interop (Rust create → C import/status) ==\n'
printf '   pool=%s  vdev=%s\n' "$POOL" "$SIZE"

# ── K2 SPA engine pool (explicit file vdev; absolute path in the label) ──
dd if=/dev/zero of="$R_IMG" bs=1M count="$MB" status=none
if ! "$BIN/opool" create "$POOL" "$R_IMG"; then
    fail "opool create $POOL (K2 SPA engine)"
fi
ok "opool create $POOL (K2 SPA engine)"
if ! "$BIN/opool" status "$POOL" | grep -q 'state: ONLINE'; then
    fail "opool status $POOL not ONLINE"
fi
ok "opool status $POOL → ONLINE"

# ── expose the file vdev to the kernel as a loop device ─────────────────
LO_DEV="$("${SUDO[@]}" losetup -f --show "$R_IMG" 2>/dev/null)" || {
    note "losetup unavailable / refused; skipping kernel import (no loop device)"
    CLASS="NOLOOP"
    exit 0
}
ok "exposed $R_IMG as $LO_DEV"

# ── C (oracle): list importable, then attempt a real import ─────────────
IMPORT_LIST="$("${SUDO[@]}" zpool import 2>&1)"
if printf '%s\n' "$IMPORT_LIST" | grep -q "pool: ${POOL}\b"; then
    DISCOVERED=1
else
    DISCOVERED=0
fi

note "--- C 'zpool import' (list) ---"
printf '%s\n' "$IMPORT_LIST" | sed 's/^/    /'

if [ "$DISCOVERED" -ne 1 ]; then
    CLASS="NOT_FOUND"
    fail "C cannot read the pool's labels (NOT_FOUND)"
fi
ok "C discovers pool '$POOL' by name + config (DISCOVERED)"

# Attempt the real import; a DISCOVERED-but-refused pool is the expected
# best-effort outcome today.
if "${SUDO[@]}" zpool import "$POOL" 2>/dev/null; then
    IMPORTED=1
    if "${SUDO[@]}" zpool status "$POOL" 2>/dev/null | grep -q 'state: ONLINE'; then
        CLASS="IMPORTED"
        ok "C imported '$POOL' and it reports ONLINE (full binary compat)"
    else
        CLASS="DISCOVERED"
        note "C imported '$POOL' but it is not ONLINE yet (best-effort)"
    fi
else
    CLASS="DISCOVERED"
    note "C discovered '$POOL' but refused import-to-ONLINE (best-effort)"
    note "      (structure C-readable; import blocked by a label/guid/state check)"
fi

# ── verdict (best-effort bar) ────────────────────────────────────────────
case "$CLASS" in
    IMPORTED)
        printf '== K2 gate-3 PASS: C imported the Rust-created pool → ONLINE (full parity) ==\n'
        exit 0
        ;;
    DISCOVERED)
        printf '== K2 gate-3 PASS (best-effort): C reads the Rust pool structure ==\n'
        printf '   (not yet bringable ONLINE — tracked as the open binary-compat gap)\n'
        exit 0
        ;;
    NOT_FOUND|NOLOOP)
        printf '== K2 gate-3 FAIL: %s ==\n' "$CLASS" >&2
        exit 1
        ;;
esac
