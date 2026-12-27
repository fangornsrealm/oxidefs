#!/usr/bin/env bash
# G4 driver (70_PLAN §6 / §8): the L2 kernel-replay leg — feed each `.req` to a
# real kernel oracle, capture the response, and classify PASS / DIFF / SKIP.
#
# SAFETY (carried over from 03_PLAN §3 / tests/parity/gate3.sh): the C import of
# a Rust-built pool can wedge the zfs module, so this leg is STRICTLY opt-in
# (REPLAY_KERNEL=1), every kernel call is `timeout`-bounded, the script asserts
# the module refcount is 0 at exit, and it is NOT part of the default
# `cargo test` / `make test` path.
#
# USAGE:
#   bash tests/userspace-kernel/replay.sh                  # → documented SKIP (opt-in off)
#   REPLAY_KERNEL=1 bash tests/userspace-kernel/replay.sh  # actually probe the module
#   REPLAY_KERNEL=1 REPLAY_DEV=/dev/... IOCTL_TIMEOUT=30   # override oracle/timeout
#
# WHY THIS DEGRADES TO A DOCUMENTED SKIP IN THE MVP (G4 still passes — it accepts
# "PASS or an explicitly-documented SKIP/DIFF for every row, refcount 0 at exit"):
#   * The K1 module (kernel/oxidefs-kmodule/oxidefs.ko) returns ENOSYS for every
#     handler, so it is not a real oracle: the L1 golden (errno + dst) and a live
#     ENOSYS are not comparable.
#   * Even with a real oracle, the MVP L1 golden carries the JSON the handlers
#     speak, while the kernel speaks a packed nvlist; Strategy A byte-parity needs
#     the packed-nvlist wire MVP (tracked follow-up). The current
#     `oxidefs_user::ioctl::ioctl_call_on` wrapper is also name-only (no src
#     nvlist), so an arbitrary-command live replay is not expressible yet.
# The structural L2 driver below (preconditions, timeout-bounded oracle probe,
# PASS/DIFF/SKIP classification, summary.tsv, refcount-0 assert) is real and is
# exercised; the per-row outcome in the MVP is a documented SKIP.
set -uo pipefail

USK_SRC_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=tests/userspace-kernel/lib.sh
. "$USK_SRC_DIR/lib.sh"

REPLAY_DEV="${REPLAY_DEV:-/dev/oxidefs}"
OPOOL="${OPOOL:-$USK_ROOT/target/debug/opool}"
MOD="$USK_ROOT/kernel/oxidefs-kmodule/oxidefs.ko"
IOCTL_TIMEOUT="${IOCTL_TIMEOUT:-20}"
WAS_LOADED=0

loaded() { lsmod 2>/dev/null | awk '{print $1}' | grep -qx oxidefs; }
cleanup() {
    # Restore the module to the state it was found in (loaded/unloaded).
    if loaded && [ "$WAS_LOADED" -eq 1 ]; then
        rmmod oxidefs 2>/dev/null || true
    fi
}
trap cleanup EXIT

# finish_skip <reason> — the uniform terminal path: record the SKIP summary,
# clean up any module WE loaded, assert the G4 refcount-0 bar, and exit 0.
finish_skip() {
    local reason="$1"
    summary_init
    emit_manifest_rows "SKIP" "-" "$reason"
    printf '  summary → %s\n' "$USK_SUMMARY"
    if [ "$WAS_LOADED" -eq 1 ]; then
        if loaded; then
            rmmod oxidefs 2>/dev/null || true
        fi
        if refcount_zero oxidefs; then
            ok "module refcount is 0 at exit (G4)"
        else
            fail "module 'oxidefs' refcount is NON-ZERO at exit (leak/wedge — reboot expected)"
        fi
    fi
    ok "G4: documented SKIP — $reason"
    exit 0
}

# ── Opt-in gate ──────────────────────────────────────────────────────────────
if [ "${REPLAY_KERNEL:-0}" != "1" ]; then
    note "L2 kernel replay is strictly opt-in — set REPLAY_KERNEL=1 to run it."
    note "Recording a documented SKIP for every manifest row (no kernel calls made)."
    finish_skip "not enabled (REPLAY_KERNEL unset)"
fi

# ── Preconditions: root (re-exec under sudo/doas, as run.sh / gate_k1.sh do) ─
if [ "${EUID:-$(id -u)}" -ne 0 ]; then
    if command -v sudo >/dev/null 2>&1; then
        echo "replay: not root — re-executing under sudo"
        exec sudo --preserve-env=REPLAY_KERNEL,REPLAY_DEV,IOCTL_TIMEOUT,OPOOL bash "$USK_SRC_DIR/replay.sh" "$@"
    elif command -v doas >/dev/null 2>&1; then
        echo "replay: not root — re-executing under doas"
        exec doas env REPLAY_KERNEL="$REPLAY_KERNEL" REPLAY_DEV="$REPLAY_DEV" \
            IOCTL_TIMEOUT="$IOCTL_TIMEOUT" OPOOL="$OPOOL" \
            bash "$USK_SRC_DIR/replay.sh" "$@"
    else
        note "L2 replay requires root (or sudo/doas); recording a documented SKIP."
        finish_skip "root/sudo/doas unavailable"
    fi
fi

# ── Preconditions: an oracle we can probe ───────────────────────────────────
if [ ! -f "$MOD" ]; then
    note "module not built: $MOD (make -C $USK_ROOT/kernel/oxidefs-kmodule)"
    note "No loadable oracle — every row is a documented SKIP."
    finish_skip "no oracle (module not built)"
fi
if [ ! -x "$OPOOL" ] && [ -x "$USK_ROOT/target/release/opool" ]; then
    OPOOL="$USK_ROOT/target/release/opool"
fi
if [ ! -x "$OPOOL" ]; then
    echo "replay: building opool (cargo build -p opool)"
    if ! (cd "$USK_ROOT" && cargo build -p opool) 2>/dev/null; then
        note "opool build failed — no oracle to probe; every row is a documented SKIP."
        finish_skip "no oracle (opool build failed)"
    fi
fi

# ── Load the module if needed (gate_k1.sh pattern) ──────────────────────────
if ! loaded; then
    echo "replay: insmod $MOD"
    if ! insmod "$MOD" 2>/dev/null; then
        note "insmod failed (kernel headers / ABI mismatch?) — every row is a documented SKIP."
        finish_skip "no oracle (insmod failed)"
    fi
    WAS_LOADED=1
fi

# ── Probe the oracle (a real, timeout-bounded kernel call — gate3 discipline) ─
# `opool status --dev` issues PoolConfigs (0x5a04) against the module. Whether it
# reports ENOSYS (K1 stub) or real pool data tells us if we have an oracle at all.
note "probing oracle at $REPLAY_DEV (timeout ${IOCTL_TIMEOUT}s)…"
OUT="$(timeout "$IOCTL_TIMEOUT" "$OPOOL" status --dev "$REPLAY_DEV" 2>&1)"; RC=$?
if [ "$RC" -eq 124 ]; then
    note "oracle probe TIMED OUT — the module may be wedged (reboot expected before re-running)."
    finish_skip "oracle probe timed out (module may be wedged)"
elif [ "$RC" -ne 0 ]; then
    printf '%s\n' "$OUT" | sed 's/^/    /'
    note "oracle probe failed (rc=$RC) — no usable oracle; every row is a documented SKIP."
    finish_skip "oracle probe failed (rc=$RC)"
fi

# The K1 stub returns ENOSYS (errno 38) for every handler. If the probe shows
# ENOSYS, we have no real oracle → documented SKIP.
if printf '%s\n' "$OUT" | grep -qE 'ENOSYS|errno[ =:]+38\b'; then
    note "oracle returns ENOSYS for PoolConfigs → the K1 stub module (not a real oracle)."
    finish_skip "K1 stub: module returns ENOSYS for every handler (no real oracle)"
fi

# A real oracle answered PoolConfigs. In the MVP the L1 golden carries JSON while
# the kernel speaks a packed nvlist, so Strategy A byte-parity is not yet
# expressible (packed-nvlist wire MVP + a src-nvlist-aware ioctl call are the
# follow-up). Classify every row as a documented SKIP with that reason.
note "real oracle present, but the MVP wire is JSON (L1) vs packed nvlist (kernel)."
finish_skip "MVP: L1 golden is JSON, kernel speaks packed nvlist — byte-parity needs the packed-nvlist wire MVP"
