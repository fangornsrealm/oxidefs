#!/usr/bin/env bash
# l2_ox_create_c_destroy.sh — O10 L2 re-verify (o10_destroy.md §L2 + action
# "re-verify L2 on the fixed binary"): A→B, C destroys an OX-created
# dataset, on the D9-fixed binary.
#
#   OX creates a fresh pool `l2r` with the pre-fix L2 cell's structure —
#   `l2r/data` + snapshot `l2r/data@o` + clone `l2r/data/c` (the D9
#   pool-origin clone bookkeeping surface: the origin snap's
#   `ds_next_clones_obj` type-37 ZAP, the origin dir's `dd_clones` type-52
#   ZAP, `ds_num_children`) — and exports it; C imports (the A→B leg),
#   lists, and runs the EXACT pre-fix command `zfs destroy -r l2r/data`
#   (pre-fix: kernel PANIC in `dsl_destroy_head_sync_impl`'s
#   `zap_remove_int(dd_clones)` VERIFY0, `dsl_destroy.c:1050-1101` — the
#   origin dir's `dd_clones` ZAP had no entry for the clone dsobj because
#   OX's create never added it); then C lands the shared-`empty_bpobj`
#   landmine directly (`zfs create l2r/x` + `zfs destroy l2r/x`, the M2
#   class on this direction) and `zpool destroy l2r` reclaims; dmesg stays
#   clean the whole way.
#
# Hard safety rules (matrix.sh protocol, never relax):
#   * EVERY C-side op runs under `timeout 30` (CZ_TIMEOUT).
#   * The cell is fresh and disposable (pool `l2r` — never a control
#     pool: ctest/ctest2, l3c2, o10v, o10v2, l2o are untouched).
#   * After the C phases: `dmesg` is grepped for
#     kernel panic|PANIC at|Oops|BUG|NULL pointer|general protection
#     |dbuf_write|dnode_sync (the fork's kernel-panic banner is
#     `PANIC at <func> (<file>:<line>): "<msg>"`, which the plain
#     `kernel panic` pattern misses); a HIT fails the cell.
#   * Every cell op is appended to hangmap.md + results.tsv.
#   * On failure the image + OFS_ROOT are LEFT for forensics (paths
#     printed); on success the C `zpool destroy` already reclaimed the cell.
#   * The vdev is a plain FILE (like the m2 / l3x / O10 evidence pools):
#     OX creates the pool over the image file and C imports the same file —
#     a loop device would be root-owned and unreadable by the OX user.
#     (64 MiB: C kernel vdev.c:2289 rejects leaves < SPA_MINDEVSIZE.)
#
# Usage:  l2_ox_create_c_destroy.sh
# Exit:   0 PASS, 1 FAIL, 2 harness error.
set -u

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)   # repo root
PAR=$ROOT/scratch/parity
CELL=$PAR/o10l2                 # fresh disposable cell dir
OXROOT=$PAR/o10l2_ofsroot       # throwaway OX OFS_ROOT for this cell
VDEV=$CELL/l2r.img              # the OX vdev image (64 MiB)
POOL=l2r
CZ_TIMEOUT=30
LEG_BYTES=67108864              # 64 MiB (C kernel vdev.c:2289 rejects < 64 MiB)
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
    printf '| %s | l2r | %s | %s | %s | %s | %s |\n' \
        "$(ts)" "$op" "$VDEV" "$rc" "$dm" "$note" >> "$HANGMAP"
    printf '%s\tl2r\t%s\t%s\t%s\t%s\n' "$(ts)" "$op" "$VDEV" "$rc" "$dm" >> "$RESULTS"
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

# C-side op under timeout (CWD forced to $ROOT: the vdev is stored as a path
# relative to $ROOT, the importer resolves it against CWD).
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
    # On success the C phase already ran `zpool destroy` (the reclaim bar);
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

echo "=== O10 L2 re-verify: OX create+snap+clone -> C import -> C destroy -r ($POOL, $(($LEG_BYTES / 1048576)) MiB) ==="

# ── Phase OX: create the D9 bookkeeping structure (A→B: OX writes) ─────────
out=$(run_ox opool create "$POOL" "$VDEV"); rc=$?
if [ $rc -eq 0 ]; then ok "OX create pool rc=0"; else
    echo "$out"; bad "OX create pool rc=$rc"; echo "artifacts: $CELL $OXROOT"; exit 1; fi
out=$(run_ox ofs create "$POOL/data"); rc=$?
if [ $rc -eq 0 ]; then ok "OX create data rc=0"; else
    echo "$out"; bad "OX create data rc=$rc"; echo "artifacts: $CELL $OXROOT"; exit 1; fi
out=$(run_ox ofs snapshot "$POOL/data@o"); rc=$?
if [ $rc -eq 0 ]; then ok "OX snapshot data@o rc=0"; else
    echo "$out"; bad "OX snapshot rc=$rc"; echo "artifacts: $CELL $OXROOT"; exit 1; fi
# THE D9 SURFACE: the clone of the origin snap — OX's create must seed the
# origin snap's ds_next_clones_obj (type 37) + the origin dir's dd_clones
# (type 52) ZAPs with the clone's dsobj (C dsl_dataset.c:1256-1285).
out=$(run_ox ofs clone "$POOL/data@o" "$POOL/data/c"); rc=$?
if [ $rc -eq 0 ]; then ok "OX clone data/c rc=0 (D9 bookkeeping surface)"; else
    echo "$out"; bad "OX clone rc=$rc"; echo "artifacts: $CELL $OXROOT"; exit 1; fi
out=$(run_ox ofs list --pool "$POOL" --snaps -o name); rc=$?
for needle in "$POOL/data" "$POOL/data@o" "$POOL/data/c"; do
    if printf '%s\n' "$out" | grep -qF -- "$needle"; then ok "OX list has $needle"; else
        echo "$out"; bad "OX list missing $needle"; echo "artifacts: $CELL $OXROOT"; exit 1; fi
done
out=$(run_ox opool export "$POOL"); rc=$?
if [ $rc -eq 0 ]; then ok "OX export rc=0"; else
    echo "$out"; bad "OX export rc=$rc"; echo "artifacts: $CELL $OXROOT"; exit 1; fi

# ── Phase C: THE BAR — import + the exact pre-fix command + landmine ───────
snapshot_dmesg
run_c "c: zpool import (A→B leg)" zpool import "$POOL" -d "$CELL" \
    && ok "C import rc=0" || { bad "C import rc=$?"; \
    echo "artifacts: $CELL $OXROOT (forensics: decode_mos.py over $VDEV)"; exit 1; }
run_c "c: zfs list -t all" zfs list -r -t all -o name "$POOL" \
    && ok "C list rc=0" || { bad "C list rc=$?"; exit 1; }
LIST=$(run_c "c: zfs list -t all" zfs list -r -t all -o name "$POOL" 2>/dev/null)
for needle in "$POOL/data" "$POOL/data@o" "$POOL/data/c"; do
    if printf '%s\n' "$LIST" | grep -qF -- "$needle"; then ok "C list has $needle"; else
        printf '%s\n' "$LIST" | head; bad "C list missing $needle"; exit 1; fi
done
# THE L2 BAR: the EXACT pre-fix command (pre-fix: kernel PANIC in
# dsl_destroy_head_sync_impl's zap_remove_int(dd_clones) VERIFY0 — the
# clone dsobj was missing from the origin dir's dd_clones ZAP). Now OX's
# create seeds the ZAPs (D9), so C's removal must VERIFY0-clean and rc=0.
run_c "c: zfs destroy -r (THE L2 BAR — the pre-fix PANIC command)" \
    zfs destroy -r "$POOL/data" \
    && ok "C destroy -r rc=0 (D9 dd_clones removal clean — L2 BAR)" \
    || { bad "C destroy -r rc=$? (L2 bar FAILED)"; \
    echo "artifacts: $CELL $OXROOT (forensics: decode_mos.py over $VDEV)"; exit 1; }
LIST=$(run_c "c: zfs list -t all" zfs list -r -t all -o name "$POOL" 2>/dev/null)
if printf '%s\n' "$LIST" | grep -qF -- "$POOL/data"; then
    printf '%s\n' "$LIST" | head; bad "C list: destroyed dataset STILL PRESENT"; exit 1;
else ok "C list: data + snap + clone gone (pool root survives)"; fi
# THE LANDMINE: C writes + destroys a fresh dataset on the OX-created pool
# (the shared `empty_bpobj` deadlist-seed class, M2, on the A→B direction).
run_c "c: zfs create x" zfs create "$POOL/x" \
    && ok "C create x rc=0" || { bad "C create x rc=$?"; exit 1; }
run_c "c: zfs destroy x" zfs destroy "$POOL/x" \
    && ok "C destroy x rc=0 (empty_bpobj landmine defused)" \
    || { bad "C destroy x rc=$? (empty_bpobj landmine)"; exit 1; }
run_c "c: zpool destroy (full reclaim)" zpool destroy "$POOL" \
    && ok "C zpool destroy rc=0" || { bad "C zpool destroy rc=$?"; exit 1; }
dmesg_guard "c-accept" && ok "C dmesg clean" || { bad "C dmesg"; exit 1; }

# ── roll-up + teardown ───────────────────────────────────────────────────────
cell_log "l2-full" 0 CLEAN "OX create/snap/clone -> C import/destroy-r/list/create-destroy-x/pool-destroy all rc=0"
rm -rf "$CELL" "$OXROOT"
echo
echo "=== L2 RE-VERIFY PASS: $pass ok, $failn failed — C destroys an OX-created dataset (the pre-fix PANIC command now rc=0); dmesg clean ==="
exit 0
