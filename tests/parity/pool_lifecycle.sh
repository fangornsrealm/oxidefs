#!/usr/bin/env bash
# K2 gate — pool create / status / destroy CLI parity (P01 / P03 / P04,
# PLAN_integration_test_harness.md §2; PLAN_K2.md §2 green gate items 1 & 4).
#
# Creates the *same-named* single file-vdev pool on live OpenZFS (the C
# oracle) and on the OxideFS K2 SPA engine over two identically-sized
# file vdevs, then asserts CLI parity for the three pool operations:
#
#   P01  pool create  — `create` is silent (rc=0); `status` shows ONLINE.
#   P03  pool status  — `status`, `status -v`, `list` produce identical
#                       normalized output across backends.  The nicenum
#                       columns (SIZE/ALLOC/FREE/FRAG/CAP) and the vdev
#                       path are masked, because the engine computes
#                       ALLOC/FRAG differently from C (and the vdev path
#                       differs); the health/state/dedup shape must match.
#   P04  pool destroy — `destroy` is silent (rc=0); the pool is no longer
#                       findable (`status` → "no such pool", rc=1).
#
# Root is required for the zfs (C oracle) backend; the K2 SPA engine side
# needs no root but does require `$OFS_ROOT`.  Both pools + both vdev
# images are torn down on `EXIT`.  Exit 0 on full parity, non-zero on
# the first red (harness §3).
set -u

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
RESULTS="$HERE/results"
WORK="$RESULTS/work"
POOL="${PLPOOL:-pooltest}"
SIZE="${PLSIZE:-64M}"
mkdir -p "$WORK"

C_IMG="$WORK/pl-zfs.img"
R_IMG="$WORK/pl-oxide.img"
OFS_ROOT="$WORK/pl-ofs-root"
# Engine mode for every `opool` call below.  `OFS_ROOT` is an OxideFS-specific
# env var — the C `zpool` backend ignores it, so a single export serves the
# oxide backend while leaving the zfs backend untouched.
export OFS_ROOT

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
    printf 'building opool + ofs ...\n'
    (cd "$ROOT" && cargo build -p opool -p ofs) || exit 1
fi

case "$SIZE" in
    *K*) MB=$(( ${SIZE%K} / 1024 )) ;;
    *M*) MB=$(( ${SIZE%M} )) ;;
    *G*) MB=$(( ${SIZE%G} * 1024 )) ;;
    *)   MB=$(( SIZE / 1048576 )) ;;
esac
[ "$MB" -ge 1 ] || { printf 'PLSIZE must be >= 1M (got %s)\n' "$SIZE" >&2; exit 2; }

RED=0
ok()   { printf '  ok    %s\n' "$*"; }
note() { printf '  %s\n' "$*"; }
fail() { printf '  FAIL  %s\n' "$*"; RED=1; }

# Capture a command's stdout/rc/stderr into OUT/RC/ERR.
run() {
    local errf="$WORK/err.$$"
    OUT="$("$@" 2>"$errf")"; RC=$?; ERR="$(cat "$errf" 2>/dev/null)"; rm -f "$errf"
}

# Normalize CLI output for cross-backend comparison: replace the vdev path
# with a placeholder (literal, via bash parameter expansion), mask nicenum
# tokens (48M, 128K, 23%, 1.00x, …) to `N`, collapse runs of whitespace
# (column widths follow the longest name, which differs by path length),
# and trim trailing spaces.
normalize() { # $1 = vdev path to mask, $2 = raw output
    local raw="$2"
    raw="${raw//"$1"/<VDEV>}"   # literal (non-regex) path replacement
    printf '%s\n' "$raw" \
        | sed -E -e 's/[0-9][0-9.]*[KMGTPE]*B?\%?/N/g' \
               -e 's/[[:space:]]+/ /g' -e 's/ +$//'
}

# `zpool list` is a table.  The nicenum mask above covers the SIZE/ALLOC/FREE
# columns, but the engine reports FRAG as `-` (it does not compute
# fragmentation the way C does) where C reports a percentage, so that one
# column is asymmetric to the nicenum regex.  Mask the FRAG *column* by its
# header position so the parity claim is precise: FRAG is a computed metric
# that may differ, but every other list column (NAME/CKPOINT/EXPANDSZ/CAP/
# DEDUP/HEALTH/ALTROOT) must still match.
normalize_list() { # $1 = vdev path (unused in list), $2 = raw `list` output
    local raw="$2"
    raw="${raw//"$1"/<VDEV>}"   # literal (non-regex) path replacement
    printf '%s\n' "$raw" \
        | awk 'NR==1 { for (i=1;i<=NF;i++) if ($i=="FRAG") frag=i; print; next }
               NF { if (frag) $frag="<FRAG>"; print }' \
        | sed -E -e 's/[0-9][0-9.]*[KMGTPE]*B?\%?/N/g' \
                 -e 's/[[:space:]]+/ /g' -e 's/ +$//'
}

# assert_norm_equal <testid> <desc> <c_path> <c_out> <r_path> <r_out>
assert_norm_equal() { # … <testid> <desc> <c_path> <c_out> <r_path> <r_out> [norm_fn]
    local id="$1" desc="$2" cpath="$3" cout="$4" rpath="$5" rout="$6" norm="${7:-normalize}"
    local cn rn
    cn="$("$norm" "$cpath" "$cout")"
    rn="$("$norm" "$rpath" "$rout")"
    if [ "$cn" = "$rn" ]; then
        ok "$id $desc (normalized parity)"
    else
        fail "$id $desc: cross-backend mismatch"
        printf '    --- C (oracle) ---\n%s\n' "$cn" | sed 's/^/    /'
        printf '    --- R (K2 SPA) ---\n%s\n' "$rn" | sed 's/^/    /'
    fi
}

teardown() {
    "${SUDO[@]}" zpool destroy "$POOL" 2>/dev/null || true
    "$BIN/opool" destroy "$POOL" 2>/dev/null || true
    rm -f "$C_IMG" "$R_IMG"
    rm -rf "$OFS_ROOT"
}
trap teardown EXIT
teardown   # clear stale state from any prior (possibly crashed) run

printf '== K2 pool-lifecycle parity: P01 / P03 / P04 ==\n'
printf '   pool=%s  vdev=%s  (same name, separate name spaces)\n' "$POOL" "$SIZE"

dd if=/dev/zero of="$C_IMG" bs=1M count="$MB" status=none
dd if=/dev/zero of="$R_IMG" bs=1M count="$MB" status=none

# ── P01 — pool create ────────────────────────────────────────────────────
printf 'P01 pool create\n'
run "${SUDO[@]}" zpool create "$POOL" "$C_IMG"
[ "$RC" -eq 0 ] && [ -z "$OUT" ] && ok "P01 zpool create (silent, rc=0)" || fail "P01 zpool create: rc=$RC out=[$OUT] err=[$ERR]"
run "$BIN/opool" create "$POOL" "$R_IMG"
[ "$RC" -eq 0 ] && [ -z "$OUT" ] && ok "P01 opool create (silent, rc=0)" || fail "P01 opool create: rc=$RC out=[$OUT] err=[$ERR]"

run "${SUDO[@]}" zpool status "$POOL"
case "$OUT" in *"state: ONLINE"*) ok "P01 zpool status → ONLINE" ;; *) fail "P01 zpool status not ONLINE: [$OUT]" ;; esac
run "$BIN/opool" status "$POOL"
case "$OUT" in *"state: ONLINE"*) ok "P01 opool status → ONLINE" ;; *) fail "P01 opool status not ONLINE: [$OUT]" ;; esac

# ── P03 — pool status / status -v / list ─────────────────────────────────
printf 'P03 pool status\n'
run "${SUDO[@]}" zpool status "$POOL";        CS="$OUT"
run "$BIN/opool" status "$POOL";   RS="$OUT"
assert_norm_equal P03 "status"   "$C_IMG" "$CS" "$R_IMG" "$RS"

run "${SUDO[@]}" zpool status -v "$POOL";      CV="$OUT"
run "$BIN/opool" status -v "$POOL"; RV="$OUT"
assert_norm_equal P03 "status -v" "$C_IMG" "$CV" "$R_IMG" "$RV"

run "${SUDO[@]}" zpool list "$POOL";          CL="$OUT"
run "$BIN/opool" list "$POOL";      RL="$OUT"
assert_norm_equal P03 "list" "$C_IMG" "$CL" "$R_IMG" "$RL" normalize_list

# ── P04 — pool destroy ───────────────────────────────────────────────────
printf 'P04 pool destroy\n'
run "${SUDO[@]}" zpool destroy "$POOL"
[ "$RC" -eq 0 ] && [ -z "$OUT" ] && ok "P04 zpool destroy (silent, rc=0)" || fail "P04 zpool destroy: rc=$RC out=[$OUT] err=[$ERR]"
run "$BIN/opool" destroy "$POOL"
[ "$RC" -eq 0 ] && [ -z "$OUT" ] && ok "P04 opool destroy (silent, rc=0)" || fail "P04 opool destroy: rc=$RC out=[$OUT] err=[$ERR]"

run "${SUDO[@]}" zpool status "$POOL"
[ "$RC" -eq 1 ] && case "$ERR" in *"no such pool"*) ok "P04 zpool: pool gone (status → no such pool)" ;; *) fail "P04 zpool gone: rc=$RC err=[$ERR]" ;; esac || fail "P04 zpool gone: expected rc=1, got rc=$RC"
run "$BIN/opool" status "$POOL"
[ "$RC" -eq 1 ] && case "$ERR" in *"no such pool"*) ok "P04 opool: pool gone (status → no such pool)" ;; *) fail "P04 opool gone: rc=$RC err=[$ERR]" ;; esac || fail "P04 opool gone: expected rc=1, got rc=$RC"

# ── verdict ──────────────────────────────────────────────────────────────
if [ "$RED" -eq 0 ]; then
    printf '== K2 pool-lifecycle parity PASS: P01 + P03 + P04 ==\n'
    exit 0
fi
printf '== K2 pool-lifecycle parity FAIL (see above) ==\n' >&2
exit 1
