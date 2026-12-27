#!/usr/bin/env bash
# K3 gate — pool export / import / tryimport CLI parity (P05 / P06,
# PLAN_K3.md green gate; PLAN_integration_test_harness.md §2).
#
# Creates the *same-named* single file-vdev pool on live OpenZFS (the C
# oracle) and on the OxideFS K3 SPA engine — in **separate directories**,
# so the C backend never probes (and cannot wedge on) the Rust-created
# pool, and vice versa — then asserts CLI parity for the import/export
# surface:
#
#   P05  pool export   — `export` is silent (rc=0); a re-export of an
#                        exported pool fails rc=1 "no such pool" on both
#                        backends (idempotent-error parity).
#   P06  pool import   — tryimport-list parity: both backends emit the C
#                        `zpool import` detail block (pool/id/state/action/
#                        config, pool-name + vdev-path rows) — the guid
#                        and the vdev path are masked (different per
#                        backend); `import <name>` is silent (rc=0) and
#                        `status` shows ONLINE on both; rename import
#                        (C `import <old> <new>`; the engine's
#                        unique-candidate rename) lands the pool under the
#                        new name on both.
#
# Engine-only behaviour (asserted, not cross-compared — the C oracle's
# ACTIVE-pool semantics differ: hostid vs. label state):
#
#   P06c — importing an ACTIVE-labelled pool without `-F` fails
#          ("pool is active, use -F"); with `-F` it succeeds (silent).
#
# Root is required for the zfs (C oracle) backend; the K3 SPA engine side
# needs no root but does require `$OFS_ROOT`.  All C `zpool import` /
# `destroy` calls are `timeout`-bounded (the kernel module has historically
# wedged on foreign pools).  Both pools + both vdev images are torn down
# on `EXIT`.  Exit 0 on full parity, non-zero on the first red (§3).
set -u

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
RESULTS="$HERE/results"
WORK="$RESULTS/work"
POOL="${IOPOOL:-ioexp}"
RENAME="${IORENAME:-ioexpro}"
SIZE="${IOSIZE:-64M}"
# Bound every C-side kernel call (a wedge must not hang the harness).
CTIMEOUT="${IOCTIMEOUT:-20}"
mkdir -p "$WORK"

C_DIR="$WORK/io-c"
R_DIR="$WORK/io-r"
R_DIR2="$WORK/io-r2"
C_IMG="$C_DIR/io-zfs.img"
R_IMG="$R_DIR/io-oxide.img"
R_IMG2="$R_DIR2/io-act.img"
OFS_ROOT="$WORK/io-ofs-root"
# Engine mode for every `opool` call below (the C `zpool` backend ignores
# the OxideFS-specific env var, so one export serves both sides).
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
    printf 'building opool ...\n'
    (cd "$ROOT" && cargo build -p opool) || exit 1
fi

case "$SIZE" in
    *K*) MB=$(( ${SIZE%K} / 1024 )) ;;
    *M*) MB=$(( ${SIZE%M} )) ;;
    *G*) MB=$(( ${SIZE%G} * 1024 )) ;;
    *)   MB=$(( SIZE / 1048576 )) ;;
esac
[ "$MB" -ge 1 ] || { printf 'IOSIZE must be >= 1M (got %s)\n' "$SIZE" >&2; exit 2; }

RED=0
ok()   { printf '  ok    %s\n' "$*"; }
fail() { printf '  FAIL  %s\n' "$*"; RED=1; }

# Capture a command's stdout/rc/stderr into OUT/RC/ERR.
run() {
    local errf="$WORK/err.$$"
    OUT="$("$@" 2>"$errf")"; RC=$?; ERR="$(cat "$errf" 2>/dev/null)"; rm -f "$errf"
}

# C-side wrapper: every kernel-module call is timeout-bounded; a wedge
# (timeout kill, rc=124) is a red with a note rather than a hang.
run_c() {
    local errf="$WORK/err.$$"
    OUT="$(timeout "$CTIMEOUT" "$@" 2>"$errf")"; RC=$?; ERR="$(cat "$errf" 2>/dev/null)"; rm -f "$errf"
    if [ "$RC" -eq 124 ]; then
        fail "C backend timed out after ${CTIMEOUT}s: $* (kernel module wedge?)"
    fi
}

# Normalize the `zpool import` list-mode detail block (P06a): mask the
# vdev path (the images live in different directories), mask the pool
# guid (independent per backend), drop blank lines, and collapse
# whitespace (column widths follow the name/path lengths).
normalize_list() { # $1 = image path to mask, $2 = raw list output
    local raw="$2"
    raw="${raw//"$1"/<VDEV>}"
    printf '%s\n' "$raw" \
        | sed -E -e 's/id: [0-9]+/id: <GUID>/' \
        | awk 'NF { print }' \
        | sed -E -e 's/[[:space:]]+/ /g' -e 's/ +$//'
}

teardown() {
    # The pool may live under either name, depending on how far the run
    # got; try both, bounded on the C side.
    for n in "$RENAME" "$POOL"; do
        "${SUDO[@]}" timeout "$CTIMEOUT" zpool destroy "$n" 2>/dev/null || true
        "$BIN/opool" destroy "$n" 2>/dev/null || true
    done
    rm -rf "$C_DIR" "$R_DIR" "$R_DIR2" "$OFS_ROOT"
}
trap teardown EXIT
teardown   # clear stale state from any prior (possibly crashed) run

printf '== K3 import/export parity: P05 + P06 ==\n'
printf '   pool=%s  vdev=%s  (same name, separate name spaces & dirs)\n' "$POOL" "$SIZE"

mkdir -p "$C_DIR" "$R_DIR" "$R_DIR2"
dd if=/dev/zero of="$C_IMG" bs=1M count="$MB" status=none
dd if=/dev/zero of="$R_IMG" bs=1M count="$MB" status=none

# ── setup — create the pool on both backends (the P01 contract) ─────────
run_c "${SUDO[@]}" zpool create "$POOL" "$C_IMG"
[ "$RC" -eq 0 ] || fail "setup: zpool create rc=$RC out=[$OUT] err=[$ERR]"
run "$BIN/opool" create "$POOL" "$R_IMG"
[ "$RC" -eq 0 ] || fail "setup: opool create rc=$RC out=[$OUT] err=[$ERR]"

# ── P05 — pool export (+ re-export idempotent error) ────────────────────
printf 'P05 pool export\n'
run_c "${SUDO[@]}" zpool export "$POOL"
[ "$RC" -eq 0 ] && [ -z "$OUT" ] && ok "P05 zpool export (silent, rc=0)" || fail "P05 zpool export: rc=$RC out=[$OUT] err=[$ERR]"
run "$BIN/opool" export "$POOL"
[ "$RC" -eq 0 ] && [ -z "$OUT" ] && ok "P05 opool export (silent, rc=0)" || fail "P05 opool export: rc=$RC out=[$OUT] err=[$ERR]"

run_c "${SUDO[@]}" zpool export "$POOL"
[ "$RC" -eq 1 ] && case "$ERR" in *"no such pool"*) ok "P05 zpool re-export → no such pool (rc=1)" ;; *) fail "P05 zpool re-export: rc=$RC err=[$ERR]" ;; esac || fail "P05 zpool re-export: expected rc=1, got rc=$RC"
run "$BIN/opool" export "$POOL"
[ "$RC" -eq 1 ] && case "$ERR" in *"no such pool"*) ok "P05 opool re-export → no such pool (rc=1)" ;; *) fail "P05 opool re-export: rc=$RC err=[$ERR]" ;; esac || fail "P05 opool re-export: expected rc=1, got rc=$RC"

# ── P06 — pool import (tryimport-first) ─────────────────────────────────
printf 'P06 pool import\n'
# P06a — tryimport list parity (both pools are exported right now; C
# list mode = one `show_import` detail block per candidate).
run_c "${SUDO[@]}" zpool import -d "$C_DIR"
CL="$OUT"
run "$BIN/opool" tryimport -d "$R_DIR"
RL="$OUT"
CN="$(normalize_list "$C_IMG" "$CL")"
RN="$(normalize_list "$R_IMG" "$RL")"
if [ "$CN" = "$RN" ]; then
    ok "P06a tryimport list (normalized parity)"
else
    fail "P06a tryimport list: cross-backend mismatch"
    printf '    --- C (oracle) ---\n%s\n' "$CN" | sed 's/^/    /'
    printf '    --- R (K3 SPA) ---\n%s\n' "$RN" | sed 's/^/    /'
fi
case "$RL" in *"$POOL"*) ok "P06a opool tryimport lists '$POOL'" ;; *) fail "P06a opool tryimport missing '$POOL': [$RL]" ;; esac

# P06b — import by name: silent (rc=0), then ONLINE.
run_c "${SUDO[@]}" zpool import -d "$C_DIR" "$POOL"
[ "$RC" -eq 0 ] && [ -z "$OUT" ] && ok "P06b zpool import (silent, rc=0)" || fail "P06b zpool import: rc=$RC out=[$OUT] err=[$ERR]"
run "$BIN/opool" import "$POOL" -d "$R_DIR"
[ "$RC" -eq 0 ] && [ -z "$OUT" ] && ok "P06b opool import (silent, rc=0)" || fail "P06b opool import: rc=$RC out=[$OUT] err=[$ERR]"

run_c "${SUDO[@]}" zpool status "$POOL"
case "$OUT" in *"state: ONLINE"*) ok "P06b zpool status → ONLINE" ;; *) fail "P06b zpool status not ONLINE: [$OUT]" ;; esac
run "$BIN/opool" status "$POOL"
case "$OUT" in *"state: ONLINE"*) ok "P06b opool status → ONLINE" ;; *) fail "P06b opool status not ONLINE: [$OUT]" ;; esac

# P06c — rename import (C `import <oldname> <newname>`; engine unique-
# candidate rename: import with a name that matches no candidate label).
run_c "${SUDO[@]}" zpool export "$POOL"
[ "$RC" -eq 0 ] || fail "P06c zpool export (pre-rename): rc=$RC err=[$ERR]"
run "$BIN/opool" export "$POOL"
[ "$RC" -eq 0 ] || fail "P06c opool export (pre-rename): rc=$RC err=[$ERR]"

run_c "${SUDO[@]}" zpool import -d "$C_DIR" "$POOL" "$RENAME"
[ "$RC" -eq 0 ] && [ -z "$OUT" ] && ok "P06c zpool import rename (silent, rc=0)" || fail "P06c zpool import rename: rc=$RC out=[$OUT] err=[$ERR]"
run "$BIN/opool" import "$RENAME" -d "$R_DIR"
[ "$RC" -eq 0 ] && [ -z "$OUT" ] && ok "P06c opool import (rename, silent, rc=0)" || fail "P06c opool import rename: rc=$RC out=[$OUT] err=[$ERR]"

run_c "${SUDO[@]}" zpool list "$RENAME"
case "$OUT" in *"$RENAME"*) ok "P06c zpool list shows '$RENAME'" ;; *) fail "P06c zpool list missing '$RENAME': [$OUT]" ;; esac
case "$OUT" in *"$POOL "*|*"  $POOL"*) fail "P06c zpool list still shows old name '$POOL'" ;; *) ok "P06c zpool list no longer shows '$POOL'" ;; esac
run "$BIN/opool" list
case "$OUT" in *"$RENAME"*) ok "P06c opool list shows '$RENAME'" ;; *) fail "P06c opool list missing '$RENAME': [$OUT]" ;; esac
case "$OUT" in *"$POOL "*|*"  $POOL"*) fail "P06c opool list still shows old name '$POOL'" ;; *) ok "P06c opool list no longer shows '$POOL'" ;; esac

# P06d — engine-only: the ACTIVE-state gate and `-F` (C's ACTIVE semantics
# are hostid-based, so this is asserted on the engine side only).
printf 'P06d engine ACTIVE gate (-F)\n'
dd if=/dev/zero of="$R_IMG2" bs=1M count="$MB" status=none
run "$BIN/opool" create act2 "$R_IMG2"
[ "$RC" -eq 0 ] || fail "P06d opool create act2: rc=$RC err=[$ERR]"
run "$BIN/opool" import act2x -d "$R_DIR2"
[ "$RC" -eq 1 ] && case "$ERR" in *"active, use -F"*) ok "P06d import ACTIVE without -F → refused (rc=1)" ;; *) fail "P06d import ACTIVE w/o -F: rc=$RC err=[$ERR]" ;; esac || fail "P06d import ACTIVE w/o -F: expected rc=1, got rc=$RC"
run "$BIN/opool" import act2x -d "$R_DIR2" -F
[ "$RC" -eq 0 ] && [ -z "$OUT" ] && ok "P06d import ACTIVE with -F (silent, rc=0)" || fail "P06d import ACTIVE -F: rc=$RC out=[$OUT] err=[$ERR]"
run "$BIN/opool" list
case "$OUT" in *"act2x"*) ok "P06d list shows forced import 'act2x'" ;; *) fail "P06d list missing 'act2x': [$OUT]" ;; esac
run "$BIN/opool" destroy act2x
[ "$RC" -eq 0 ] || fail "P06d opool destroy act2x: rc=$RC err=[$ERR]"
# act2 and act2x share one device image: destroying act2x wiped the
# labels (vdev_label_clear), so act2 can no longer be opened (C would
# behave the same — a destroyed pool's labels are gone). Expect the
# engine's "no such pool" (rc=1), not success.
run "$BIN/opool" destroy act2
[ "$RC" -eq 1 ] && case "$ERR" in *"no such pool"*) ok "P06d destroy act2 after shared act2x → no such pool (rc=1)" ;; *) fail "P06d destroy act2: rc=$RC err=[$ERR]" ;; esac || fail "P06d destroy act2: expected rc=1, got rc=$RC"

# ── verdict ──────────────────────────────────────────────────────────────
if [ "$RED" -eq 0 ]; then
    printf '== K3 import/export parity PASS: P05 + P06 ==\n'
    exit 0
fi
printf '== K3 import/export parity FAIL (see above) ==\n' >&2
exit 1
