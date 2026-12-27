#!/usr/bin/env bash
# K1 green-gate script (PLAN_K1.md §2)
#
# Asserts all three K1 gate conditions:
#   1. `insmod oxidefs.ko` succeeds and `/dev/oxidefs` is present.
#   2. `opool status` still works via `/dev/zfs` with the module loaded.
#   3. `opool status --dev /dev/oxidefs` → all 58 `IocCmd` variants return
#      their M2-class errno (25 implemented → errno != ENOSYS; 19
#      registered-not-implemented → ENOTSUP 95; 14 unregistered → ENOTTY 25).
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
    # sudo or doas, whichever is on this host.
    if command -v sudo >/dev/null 2>&1; then
        echo "gate_k1: not root — re-executing under sudo"
        exec sudo --preserve-env=OPOOL bash "$0" "$@"
    elif command -v doas >/dev/null 2>&1; then
        echo "gate_k1: not root — re-executing under doas"
        exec doas env OPOOL="$OPOOL" bash "$0" "$@"
    else
        echo "gate_k1: root required (no sudo or doas on this host)" >&2
        exit 1
    fi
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

# ── Hygiene: no GOTPCREL relocations (relocation-model=static preserved) ─
# `R_X86_64_GOTPCREL` is what `-Crelocation-model=pic` emits for `&dyn Trait`
# vtable halves, and the kernel's `apply_relocations()` rejects it ("Invalid
# module format" / "Unknown rela relocation"). A non-zero count means the
# `pic` re-introduction regressed back in — fail before insmod.
echo "=== Hygiene: oxidefs.ko carries no GOTPCREL relocations ==="
GOTPCREL="$(readelf -rW "$MOD" 2>/dev/null | grep -c 'GOTPCREL' || true)"
GOTPCREL="${GOTPCREL:-0}"
if [[ $GOTPCREL -eq 0 ]]; then
    pass "no R_X86_64_GOTPCREL relocations (relocation-model=static preserved)"
else
    readelf -rW "$MOD" 2>/dev/null | grep 'GOTPCREL' | head
    fail "$GOTPCREL GOTPCREL relocation(s) in $MOD — -Crelocation-model=pic was re-introduced (the kernel's apply_relocations() rejects them)"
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

# ── Gate 3: all 58 codes return their M2-class errno ──────────────────────
echo "=== Gate 3: all 58 codes return their M2-class errno on /dev/oxidefs ==="
if "$OPOOL" status --dev "$DEVPATH" >"$OUT" 2>&1; then
    pass "opool status --dev $DEVPATH exited 0"
else
    fail "opool status --dev $DEVPATH exited non-zero"
fi

OK_COUNT="$(grep -c ' ok$' "$OUT" || true)"
if [[ $OK_COUNT -eq 58 ]]; then
    pass "58/58 commands returned their M2-class errno (25 implemented / 19 ENOTSUP / 14 ENOTTY)"
else
    show "$OUT"
    fail "only $OK_COUNT/58 commands returned their M2-class errno"
fi

rm -f "$OUT"

echo "=== green gate: ALL PASSED (M2 dispatch classification) ==="
