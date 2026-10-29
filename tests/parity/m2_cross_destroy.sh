#!/usr/bin/env bash
# m2_cross_destroy.sh — O11 P4.1 M2 acceptance (99.08 §2 Phase 0 P0.1 / §4 P4.1):
# the cross-backend two-destroy bar, crash-safe.
#
#   C creates a fresh pool `m2` with two datasets (the C golden), exports
#   it; OX imports it and DESTROYS BOTH DATASETS — `m2/other` then
#   `m2/data` (the M2 op — two consecutive OX destroys on a C pool; the
#   second destroy is where the B1 `empty_bpobj` landmine fires pre-fix:
#   the pool-shared seed is unconditionally freed on the first destroy
#   and dangles on the second), and exports it; C re-imports (the bar —
#   C must accept the post-OX state), then LANDMINES the shared
#   `empty_bpobj` directly: `zfs create m2/x` (the new dataset's deadlist
#   seeds against the pool-shared `empty_bpobj`) + `zfs destroy m2/x`
#   (C's `dsl_deadlist_free` iterates the shared seed — a dangling
#   object / underflowed `EMPTY_BPOBJ` refcount here is a kernel PANIC,
#   the B1 class), and `zpool destroy m2` reclaims the remainder; dmesg
#   stays clean the whole way.
#
# Hard safety rules (matrix.sh protocol, never relax):
#   * EVERY C-side op runs under `timeout 30` (CZ_TIMEOUT).
#   * The cell is fresh and disposable (pool `m2` — never a control
#     pool: ctest/ctest2, l3c2, o10v, o10v2 are untouched).
#   * After the C phases: `dmesg` is grepped for
#     kernel panic|PANIC at|Oops|BUG|NULL pointer|general protection
#     |dbuf_write|dnode_sync (the fork's kernel-panic banner is
#     `PANIC at <func> (<file>:<line>): "<msg>"`, which the plain
#     `kernel panic` pattern misses); a HIT fails the cell.
#   * Every cell op is appended to hangmap.md + results.tsv.
#   * On failure the images + OFS_ROOT are LEFT for forensics (paths
#     printed); on success the C2 `zpool destroy` already reclaimed the
#     cell.
#   * The vdev is a plain FILE (like the l3x / O10 evidence pools):
#     C creates the pool over the image file and OX opens the same file
#     — a loop device would be root-owned and unreadable by the OX user.
#     (64 MiB: C kernel vdev.c:2289 rejects leaves < SPA_MINDEVSIZE,
#      no force bypass.)
#
# Usage:  m2_cross_destroy.sh
# Exit:   0 PASS, 1 FAIL, 2 harness error.
set -u

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)   # repo root
PAR=$ROOT/scratch/parity
CELL=$PAR/o11m2                   # fresh disposable cell dir
OXROOT=$PAR/o11m2_ofsroot         # throwaway OX OFS_ROOT for this cell
ALTROOT=$CELL/altroot             # C altroot (payload write only)
VDEV=$CELL/m2.img                 # the C vdev image (64 MiB, = SPA_MINDEVSIZE)
POOL=m2
CZ_TIMEOUT=30
LEG_BYTES=67108864                # 64 MiB (C kernel vdev.c:2289 rejects < 64 MiB, no force bypass)
HANGMAP=$PAR/hangmap.md
RESULTS=$PAR/results.tsv
DM_BASE=$CELL/.dmesg_base

pass=0
failn=0
ok()   { printf '  ok    %s\n' "$1"; pass=$((pass + 1)); }
bad()  { printf '  FAIL  %s\n' "$1"; failn=$((failn + 1)); }

ts() { date -u +%H:%M:%SZ; }
cell_log() { # op rc dm note
    local op=$1 rc=$2 dm=$3 note=${4:-}
    printf '| %s | m2 | %s | %s | %s | %s | %s |\n' \
        "$(ts)" "$op" "$VDEV" "$rc" "$dm" "$note" >> "$HANGMAP"
    printf '%s\tm2\t%s\t%s\t%s\t%s\n' "$(ts)" "$op" "$VDEV" "$rc" "$dm" >> "$RESULTS"
}

# --- dmesg guard (matrix.sh protocol) ---------------------------------------
snapshot_dmesg() {
    sudo dmesg 2>/dev/null | wc -l | tr -d ' ' > "$DM_BASE" 2>/dev/null || echo 0 > "$DM_BASE"
}
dmesg_guard() { # desc → returns 0 clean, 1 hits (prints them); logs the line
    local desc=$1 base n new hits
    base=$(cat "$DM_BASE" 2>/dev/null || echo 0)
    n=$(sudo dmesg 2>/dev/null | wc -l)
    if [ "$n" -gt "$base" ]; then
        new=$(sudo dmesg 2>/dev/null | tail -n $((n - base)))
    else
        new=$(sudo dmesg 2>/dev/null | tail -n 40)
    fi
    hits=$(printf '%s\n' "$new" | grep -Ei 'kernel panic|PANIC at|Oops:|BUG: |NULL pointer|general protection|dbuf_write|dnode_sync')
    if [ -n "$hits" ]; then
        printf '%s\n' "$hits"
        cell_log "$desc" 0 DIRTY "dmesg hits (see log)"
        return 1
    fi
    return 0
}

# C-side op under timeout (CWD forced to $ROOT: OX/C pool vdevs are stored
# as paths relative to $ROOT, the importer resolves them against CWD).
run_c() { # desc cmd...
    local desc=$1; shift
    ( cd "$ROOT" && sudo timeout "$CZ_TIMEOUT" "$@" )
    local rc=$?
    [ $rc -eq 124 ] && echo "  TIMEOUT after ${CZ_TIMEOUT}s: $desc"
    return $rc
}

# OX-side op (CWD forced to $ROOT for the relative vdev path).
run_ox() { # bin args...
    ( cd "$ROOT" && OFS_ROOT="$OXROOT" "$ROOT/target/release/$@" )
}

teardown() {
    # On success the C2 phase already ran `zpool destroy` (the reclaim bar);
    # on FAILURE the artifacts must stay importable for forensics, so the
    # best we may do is a non-destructive export (no-op if already exported).
    if [ "$failn" -eq 0 ]; then
        run_c "teardown zpool destroy $POOL" zpool destroy "$POOL" >/dev/null 2>&1 || true
    else
        run_c "teardown zpool export $POOL" zpool export "$POOL" >/dev/null 2>&1 || true
    fi
}

# --- preconditions -----------------------------------------------------------
command -v zpool >/dev/null 2>&1 || { echo "harness: zpool missing (C side)" >&2; exit 2; }
command -v zfs   >/dev/null 2>&1 || { echo "harness: zfs missing (C side)" >&2; exit 2; }
sudo -n true 2>/dev/null          || { echo "harness: passwordless sudo required (C side)" >&2; exit 2; }
[ -x "$ROOT/target/release/opool" ] || { echo "harness: release opool missing (cargo build --release -p opool)" >&2; exit 2; }
[ -x "$ROOT/target/release/ofs"   ] || { echo "harness: release ofs missing (cargo build --release -p ofs)" >&2; exit 2; }
run_c "pre: pool $POOL must not exist" zpool list "$POOL" >/dev/null 2>&1 && {
    echo "harness: pool $POOL already exists (destroy it or rename the cell)" >&2; exit 2; }

rm -rf "$CELL" "$OXROOT"
mkdir -p "$CELL" "$OXROOT"
dd if=/dev/zero of="$VDEV" bs=1M count=$((LEG_BYTES / 1048576)) status=none
trap teardown EXIT

echo "=== O11 P4.1 M2: C create -> OX two destroys -> C accept+landmine ($POOL, $(($LEG_BYTES / 1048576)) MiB) ==="

# ── Phase C1: the C golden (two datasets, one with payload) ─────────────────
snapshot_dmesg
run_c "c: zpool create"  zpool create -o altroot="$ALTROOT" "$POOL" "$VDEV" \
    && ok "C create rc=0" || { bad "C create rc=$?"; exit 1; }
run_c "c: zfs create data" zfs create "$POOL/data" \
    && ok "C create data rc=0" || { bad "C create data"; exit 1; }
run_c "c: zfs create other" zfs create "$POOL/other" \
    && ok "C create other rc=0" || { bad "C create other"; exit 1; }
# 1 MiB of payload into `m2/data`: OX's destroy then frees REAL blocks, so
# the dataset's deadlist carries real entries (the B1 `dsl_deadlist_free`
# landmine below iterates them against the shared `empty_bpobj`). The
# altroot tree is root-owned (created by zpool), so the write runs as sudo.
sudo dd if=/dev/urandom of="$ALTROOT/$POOL/data/f" bs=1M count=1 status=none \
    || { echo "harness: payload write to $ALTROOT failed" >&2; exit 2; }
run_c "c: zpool sync (quiesce)" zpool sync "$POOL" \
    && ok "C sync rc=0" || { bad "C sync"; exit 1; }
run_c "c: zpool export" zpool export "$POOL" \
    && ok "C export rc=0" || { bad "C export"; exit 1; }
dmesg_guard "c1-create" && ok "C1 dmesg clean" || { bad "C1 dmesg"; exit 1; }

# ── Phase OX: import, list, DESTROY BOTH DATASETS, export ───────────────────
out=$(run_ox opool import "$POOL" -d "$CELL"); rc=$?
if [ $rc -eq 0 ]; then ok "OX import rc=0"; else
    echo "$out"; bad "OX import rc=$rc"; echo "artifacts: $CELL $OXROOT"; exit 1; fi
out=$(run_ox ofs list --pool "$POOL" --snaps -o name); rc=$?
for needle in "$POOL/data" "$POOL/other"; do
    if printf '%s\n' "$out" | grep -qF -- "$needle"; then ok "OX list has $needle"; else
        echo "$out"; bad "OX list missing $needle"; echo "artifacts: $CELL $OXROOT"; exit 1; fi
done
# FIRST OX destroy on the C pool (rc=0 — the B1 repro's first destroy).
out=$(run_ox ofs destroy "$POOL/other"); rc=$?
if [ $rc -eq 0 ]; then ok "OX destroy other rc=0 (first destroy)"; else
    echo "$out"; bad "OX destroy other rc=$rc"; echo "artifacts: $CELL $OXROOT"; exit 1; fi
# THE M2 OP: the SECOND consecutive OX destroy (pre-fix the B1 landmine:
# the pool-shared `empty_bpobj` was freed by the first destroy and the
# second trips `NotFound`; now both rc=0 — 99.08 §2 M2 bar).
out=$(run_ox ofs destroy "$POOL/data"); rc=$?
if [ $rc -eq 0 ]; then ok "OX destroy data rc=0 (M2 op: second consecutive destroy)"; else
    echo "$out"; bad "OX destroy data rc=$rc (M2 bar FAILED)"; \
    echo "artifacts: $CELL $OXROOT (forensics: decode_mos.py over $VDEV)"; exit 1; fi
# The pool root survives both destroys; the datasets are gone.
out=$(run_ox ofs list --pool "$POOL" --snaps -o name); rc=$?
printf '%s\n' "$out" | grep -qE "^$POOL\$" && ok "OX list: pool root survives" \
    || { echo "$out"; bad "OX list: pool root GONE"; exit 1; }
if printf '%s\n' "$out" | grep -qE "^$POOL/data\$|^$POOL/other\$"; then
    echo "$out"; bad "OX list: destroyed dataset STILL PRESENT"; exit 1;
else ok "OX list: both datasets gone"; fi
out=$(run_ox opool export "$POOL"); rc=$?
if [ $rc -eq 0 ]; then ok "OX export rc=0"; else
    echo "$out"; bad "OX export rc=$rc"; echo "artifacts: $CELL $OXROOT"; exit 1; fi

# ── Phase C2: THE BAR — C re-import + the empty_bpobj landmine + reclaim ────
snapshot_dmesg
run_c "c: zpool import (THE BAR)" zpool import "$POOL" -d "$CELL" \
    && ok "C import rc=0 (M2 bar)" || { bad "C import rc=$? (M2 bar FAILED)"; \
    echo "artifacts: $CELL $OXROOT (forensics: decode_mos.py over $VDEV)"; exit 1; }
# The pool root dataset is intact and usable (C accepts the name tree +
# the shared `empty_bpobj` state OX left behind).
run_c "c: zfs create x" zfs create "$POOL/x" \
    && ok "C create x rc=0" || { bad "C create x rc=$?"; exit 1; }
# THE LANDMINE: `zfs destroy m2/x` runs C's `dsl_deadlist_free` against
# the pool-shared `empty_bpobj` (the new dataset's deadlist seed — B1
# class: a dangling seed object or an underflowed `EMPTY_BPOBJ` refcount
# is a kernel PANIC here).
run_c "c: zfs destroy x (empty_bpobj landmine)" zfs destroy "$POOL/x" \
    && ok "C destroy x rc=0 (empty_bpobj landmine defused)" \
    || { bad "C destroy x rc=$? (empty_bpobj landmine)"; exit 1; }
run_c "c: zpool destroy (full reclaim)" zpool destroy "$POOL" \
    && ok "C zpool destroy rc=0" || { bad "C zpool destroy rc=$?"; exit 1; }
dmesg_guard "c2-accept" && ok "C2 dmesg clean" || { bad "C2 dmesg"; exit 1; }

# ── roll-up + teardown ───────────────────────────────────────────────────────
cell_log "m2-full" 0 CLEAN "C->OX->C two-destroy: import/list/2x-destroy/export + C import/create/destroy-x/pool-destroy all rc=0"
rm -rf "$CELL" "$OXROOT"
echo
echo "=== M2 PASS: $pass ok, $failn failed — two consecutive OX destroys on a C pool; C accepts + lands the empty_bpobj; dmesg clean ==="
exit 0
