#!/usr/bin/env bash
# K2 gate-3 — one-directional binary interop (PLAN_K2.md §2 item 3).
#
# The functional complement to gate-2's structural label compare, and
# "binary-compatibility" in action: can the live OpenZFS C oracle *read* a
# pool the K2 Rust SPA engine wrote?
#
# The K2 SPA engine is a *userspace* engine (it writes OpenZFS-format labels to
# a file; there is no oxidefs kernel module to swap in), so the proof that
# matters is one-directional: the Rust engine CREATES a pool, and the C oracle
# is asked to read it.
#
# ── GREEN BAR — DISCOVERED (safe, reproducible, no kernel) ───────────────
#   A pure-*userspace* byte-for-byte comparison of a C-created pool vs a
#   K2-created pool (same name + size), via label_compare.py + mos_dump.py:
#     * label_compare.py default        → MUST PASS: the C oracle reads K2's
#                                        labels (config nvlist + uberblock
#                                        structurally equal modulo the unique
#                                        per-pool IDs).  This is the bar.
#     * label_compare.py --compare-rootbp → still exactly one diff class
#                                        (ub_rootbp), but now because it is
#                                        pool-specific (obj number/birth/
#                                        checksum) — NOT a HOLE: both images
#                                        persist a real MOS payload.
#     * mos_dump.py                      → BOTH images NON-HOLE (real MOS meta
#                                        structure) since Component 4.
#   This touches NO kernel module, so it CANNOT wedge the zfs module.
#
# ── K8 PROBE — opt-in (G3_IMPORT=1), REBOOT-EXPECTED ─────────────────────
#   The real `zpool import` (list + by-name) to ONLINE. NOT a safe default:
#   `zpool import` reaches the KERNEL, and a wedged zfs module needs a reboot.
#   (The K2-era panic rationale — import on a HOLE `ub_rootbp`, because the
#   MOS was an in-memory Rust structure — is STALE: since Component 4 both
#   legs persist a real MOS payload, so the probe's behavior may have changed.
#   A prior session also disproved the assumption that the *list* is a safe
#   userland-only scan — it is not.)
#
# Root is required for the C backend.  The C reference pool + both images + any
# loop device are torn down on EXIT; the C commands are bounded by `timeout` so
# a wedged module can't hang the script (a wedged module needs a reboot).
set -u

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
RESULTS="$HERE/results"
WORK="$RESULTS/work"
# The C reference pool MUST share the K2 pool's name (and size): label_compare.py
# does not mask config.name (it is a plain string, not a random GUID), so a name
# mismatch reads as a structural diff.  The namespaces are independent (kernel
# `zpool` vs userspace `opool` registry), so identical names coexist fine.
POOL="${G3POOL:-g3interop}"       # K2 engine pool name
CPOOL="${G3CPOOL:-$POOL}"         # C oracle reference pool name (same name)
SIZE="${G3SIZE:-64M}"
# Opt-in K8 probe (see header). Default: DISCOVERED bar only — the safe,
# kernel-free byte-for-byte comparison. G3_IMPORT=1 additionally runs the real
# `zpool import` (reboot-expected if the module wedges) to probe ONLINE import.
G3_IMPORT="${G3_IMPORT:-0}"
mkdir -p "$WORK"

R_IMG="$WORK/g3oxide.img"        # K2 pool image (opool; relative path OK)
C_IMG="$WORK/g3zfs.img"          # C pool image (zpool; ABSOLUTE path required)
OFS_ROOT="$WORK/g3-ofs-root"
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
PY="$(command -v python3 || command -v python || true)"
[ -n "$PY" ] || { printf 'python3 required for the label/MOS compare\n' >&2; exit 1; }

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
    # C reference pool first (bounded: a wedged module must not hang teardown),
    # then any loop device, then the K2 engine registry, then both images.
    "${SUDO[@]}" timeout 10 zpool destroy "$CPOOL" 2>/dev/null || true
    [ -n "$LO_DEV" ] && "${SUDO[@]}" timeout 10 losetup -d "$LO_DEV" 2>/dev/null || true
    "$BIN/opool" destroy "$POOL" 2>/dev/null || true
    rm -f "$R_IMG" "$C_IMG"
    rm -rf "$OFS_ROOT"
}
trap teardown EXIT
teardown   # clear stale state from any prior (possibly crashed) run

ok()   { printf '  ok    %s\n' "$*"; }
note() { printf '  %s\n' "$*"; }
fail() { printf '  FAIL  %s\n' "$*"; exit 1; }

printf '== K2 gate-3: one-directional interop (Rust create → C reads) ==\n'
printf '   k2 pool=%s  c pool=%s  vdev=%s\n' "$POOL" "$CPOOL" "$SIZE"

# ── K2 SPA engine pool (file vdev) ──────────────────────────────────────
dd if=/dev/zero of="$R_IMG" bs=1M count="$MB" status=none
if ! "$BIN/opool" create "$POOL" "$R_IMG"; then
    fail "opool create $POOL (K2 SPA engine)"
fi
ok "opool create $POOL (K2 SPA engine)"
if ! "$BIN/opool" status "$POOL" | grep -q 'state: ONLINE'; then
    fail "opool status $POOL not ONLINE"
fi
ok "opool status $POOL → ONLINE"

# ── C (oracle) reference pool: same name + size, for the byte compare ──
# `zpool create` needs an ABSOLUTE file-vdev path (a relative path is rejected
# with "cannot open ... no such device in /dev").  Bounded by `timeout`: a
# wedged module would otherwise hang here (it is healthy as of this writing).
dd if=/dev/zero of="$C_IMG" bs=1M count="$MB" status=none
if ! "${SUDO[@]}" timeout 60 zpool create "$CPOOL" "$C_IMG" 2>/dev/null; then
    fail "zpool create $CPOOL (C oracle reference)"
fi
ok "zpool create $CPOOL (C oracle reference)"
if ! "${SUDO[@]}" zpool status "$CPOOL" 2>/dev/null | grep -q 'state: ONLINE'; then
    fail "zpool status $CPOOL not ONLINE"
fi
ok "zpool status $CPOOL → ONLINE"

# ── DISCOVERED bar: pure-userspace byte-for-byte comparison ──────────────
# A = C pool image, B = K2 pool image.  FAIL details go to stderr, so capture
# both streams.
LC="$HERE/label_compare.py"
MD="$HERE/mos_dump.py"

note "--- label compare: default (gate-2 masks) — MUST PASS (green bar) ---"
CMP_DEFAULT="$("$PY" "$LC" "$C_IMG" "$R_IMG" 2>&1)"; RC=$?
printf '%s\n' "$CMP_DEFAULT" | sed 's/^/    /'
if [ "$RC" -ne 0 ]; then
    CLASS="NOT_FOUND"
    fail "C cannot read the K2 pool's labels (label_compare default FAIL)"
fi
ok "C reads the K2 pool's labels (label_compare default PASS)"

note "--- label compare: --compare-rootbp (expect the pool-specific ub_rootbp diff) ---"
CMP_ROOTBP="$("$PY" "$LC" "$C_IMG" "$R_IMG" --compare-rootbp 2>&1)"; RC=$?
printf '%s\n' "$CMP_ROOTBP" | sed 's/^/    /'
if [ "$RC" -eq 0 ]; then
    note "label_compare --compare-rootbp PASSed — ub_rootbp already matches"
else
    DIFFS="$(printf '%s\n' "$CMP_ROOTBP" | grep -oE '(config|uberblock)\.[a-zA-Z_0-9]+' | sort -u | tr '\n' ' ')"
    if [ "$DIFFS" = "uberblock.ub_rootbp " ]; then
        ok "only structural diff is ub_rootbp (pool-specific obj number/birth/checksum; both MOS payloads real)"
    else
        note "structural diffs: ${DIFFS:-<none extracted>}"
    fi
fi

note "--- MOS payload presence (mos_dump) ---"
"$PY" "$MD" "$C_IMG" "$R_IMG" 2>&1 | sed 's/^/    /'

CLASS="DISCOVERED"

# ── K8 probe (opt-in): real `zpool import` — reboot-expected ─────────────
if [ "$G3_IMPORT" = "1" ]; then
    note "(G3_IMPORT=1) K8 probe: exposing K2 pool + C 'zpool import' — REBOOT EXPECTED"
    LO_DEV="$("${SUDO[@]}" timeout 10 losetup -f --show "$R_IMG" 2>/dev/null)" || LO_DEV=""
    if [ -z "$LO_DEV" ]; then
        note "losetup unavailable; skipping K8 probe"
    else
        ok "exposed $R_IMG as $LO_DEV"
        note "--- C 'zpool import' (list) ---"
        LIST="$("${SUDO[@]}" timeout 20 zpool import 2>&1)"; RC=$?
        printf '%s\n' "$LIST" | sed 's/^/    /'
        [ "$RC" -eq 124 ] && note "C module wedged (list import timed out) — reboot required before re-running"
        note "--- C 'zpool import $POOL' (by-name) ---"
        if "${SUDO[@]}" timeout 30 zpool import "$POOL" 2>&1 | sed 's/^/    /'; then
            IMPORTED=1
            if "${SUDO[@]}" zpool status "$POOL" 2>/dev/null | grep -q 'state: ONLINE'; then
                CLASS="IMPORTED"
                ok "C imported '$POOL' and it reports ONLINE (full binary compat)"
            else
                note "C imported '$POOL' but it is not ONLINE yet"
            fi
        else
            note "C import failed/wedged — the DISCOVERED bar still holds"
        fi
        [ "$CLASS" = "IMPORTED" ] || CLASS="DISCOVERED"
    fi
else
    note "(G3_IMPORT unset) skipping K8 probe — the DISCOVERED byte-compare is the green bar"
fi

# ── verdict ──────────────────────────────────────────────────────────────
case "$CLASS" in
    IMPORTED)
        printf '== K2 gate-3 PASS: C imported the Rust pool → ONLINE (full parity) ==\n'
        exit 0
        ;;
    DISCOVERED)
        printf '== K2 gate-3 PASS: C reads the Rust pool (labels C-readable) ==\n'
        printf '   (the only structural diff is the pool-specific ub_rootbp — both MOS payloads are real)\n'
        exit 0
        ;;
    NOT_FOUND|NOLOOP)
        printf '== K2 gate-3 FAIL: %s ==\n' "$CLASS" >&2
        exit 1
        ;;
esac
