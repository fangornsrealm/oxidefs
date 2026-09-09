#!/usr/bin/env bash
# K1 green-gate script (PLAN_K1.md §2)
#
# Asserts all three K1 gate conditions:
#   1. `insmod oxidefs.ko` succeeds and `/dev/oxidefs` is present.
#   2. `opool status` still works via `/dev/zfs` with the module loaded.
#   3. `opool status --dev /dev/oxidefs` → all 44 MVP codes return
#      ENOSYS (errno 38), proving the dispatch table is complete.
#
# Root is required; the script re-execs itself under sudo if needed.
# The module is restored to the state it was found in (loaded/unloaded).
#
# Usage: bash tests/kernel/gate_k1.sh   (or `make gate-k1`)

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
MOD="$ROOT/kernel/oxidefs-kmodule/oxidefs.ko"
DEVPATH="/dev/oxidefs"
OPOOL="${OPOOL:-$ROOT/target/debug/opool}"

# ── Prerequisite: root ──────────────────────────────────────────────────
if [[ $EUID -ne 0 ]]; then
    echo "gate_k1: not root — re-executing under sudo"
    exec sudo --preserve-env=OPOOL bash "$0" "$@"
fi

pass() { echo "  [PASS] $1"; }
fail() { echo "  [FAIL] $1" >&2; exit 1; }
show() { sed 's/^/    /' "$1"; }

loaded() { lsmod | awk '{print $1}' | grep -qx oxidefs; }

# ── Prerequisites: module built, opool available ───────────────────────
[[ -f $MOD ]] || fail "module not built: $MOD (make -C $ROOT/kernel/oxidefs-kmodule)"
if [[ ! -x $OPOOL ]]; then
    if [[ -x $ROOT/target/release/opool ]]; then
        OPOOL="$ROOT/target/release/opool"
    else
        echo "gate_k1: building opool (cargo build -p opool)"
        (cd "$ROOT" && cargo build -p opool) || fail "cargo build -p opool"
    fi
fi

# ── Reset to a clean state so gate 1 exercises a real insmod ───────────
WAS_LOADED=0
if loaded; then
    WAS_LOADED=1
    echo "gate_k1: oxidefs already loaded — rmmod-ing for a clean gate-1 test"
    rmmod oxidefs
fi

cleanup() {
    if loaded && [[ $WAS_LOADED -eq 0 ]]; then
        rmmod oxidefs || true
    fi
}
trap cleanup EXIT

# ── Gate 1: insmod + device node ───────────────────────────────────────
echo "=== Gate 1: insmod oxidefs.ko, /dev/oxidefs present ==="
insmod "$MOD" || fail "insmod $MOD"
pass "insmod oxidefs.ko"

[[ -c $DEVPATH ]] || fail "$DEVPATH missing after insmod"
pass "$DEVPATH present ($(stat -c '%a %U:%G' "$DEVPATH"))"

# ── Gate 2: /dev/zfs path unaffected by the new module ─────────────────
echo "=== Gate 2: opool status via /dev/zfs still works ==="
OUT="$(mktemp)"
if "$OPOOL" status >"$OUT" 2>&1; then
    pass "opool status (via /dev/zfs)"
    show "$OUT"
else
    fail "opool status (via /dev/zfs)"
fi

# ── Gate 3: all 44 MVP codes return ENOSYS ─────────────────────────────
echo "=== Gate 3: all 44 MVP codes return ENOSYS on /dev/oxidefs ==="
if "$OPOOL" status --dev "$DEVPATH" >"$OUT" 2>&1; then
    pass "opool status --dev $DEVPATH exited 0"
else
    fail "opool status --dev $DEVPATH exited non-zero"
fi

OK_COUNT="$(grep -c ' ok$' "$OUT" || true)"
if [[ $OK_COUNT -eq 44 ]]; then
    pass "44/44 commands returned errno 38 (ENOSYS)"
else
    show "$OUT"
    fail "only $OK_COUNT/44 commands returned ENOSYS"
fi

rm -f "$OUT"

echo "=== K1 green gate: ALL PASSED ==="
