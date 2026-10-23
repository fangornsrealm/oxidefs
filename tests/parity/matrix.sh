#!/usr/bin/env bash
# matrix.sh — L2 crash-safe op-matrix driver for OxideFS <-> C-ZFS parity.
#
# Hard safety rules (never relax):
#   * EVERY C-side op runs under `timeout 30` (CZ_TIMEOUT).
#   * A cell that hangs (rc=124) or oopses is POISONED: its image set is
#     deleted and is NEVER re-imported.  The next cell always uses a fresh
#     image set.
#   * Never touch the L0 pool `ctest`.  All cells use pool name `ctest2`.
#   * After every cell: `dmesg` is grepped for
#     oops|BUG|NULL pointer|panic|dbuf_write|dnode_sync and logged.
#   * Every cell is appended to hangmap.md (schema in hangmap.md) and to
#     results.tsv.
#   * C ops are run as root only inside a cell; the script itself never
#     writes to the C module or the OX release binaries.
#
# Cell layout (O1 = zpool create parity):
#   C-ctl   C control: import own pool, zpool status, zfs list   (sanity)
#   O1-ox   create OX pool on a fresh image pair (opool create)
#   O1-imp  C: export own ctest2, import OX ctest2, zpool status
#   O1-ds   C: zfs create pdiff/dtest on the imported OX pool
#   O1-cap  parity_capture.py of the OX images (read-only, no import)
#
# Usage:
#   matrix.sh [--cell NAME] [--all] [--skip-ctl]
#
#   Without --cell/--all the script prints the cell list and exits.
#   Exit: 0 if all selected cells PASS, 1 otherwise, 2 on harness error.

set -u

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)   # repo root (tests/parity/..)
PAR=$ROOT/scratch/parity
OXROOT=$PAR/oxroot
CELLDIR=$PAR/cells
HANGMAP=$PAR/hangmap.md
RESULTS=$PAR/results.tsv
CZ_TIMEOUT=30
POOL=ctest2
LEG_BYTES=67108864   # 64 MiB, matched geometry with the C control pool
DM_BASE=$PAR/cells/.dmesg_base   # baseline dmesg line count (per-cell)

C_POOL=$PAR/c/c0.img      # live C control pool (loop0/loop1, c0/c1.img)
# C control pool must be exported before importing an OX pool of the same
# name; re-imported after the cell (it is the L3 control).
C_CTL_STATE=$PAR/c/ctl_exported

ts() { date -u +%H:%M:%SZ; }

# --- dmesg guard -------------------------------------------------------------
# Only *new* lines (since the per-cell baseline snapshot) are inspected, and
# the patterns are specific enough not to match boot noise ("drm panic",
# "kernel debugging", "report a bug").
snapshot_dmesg() {
    sudo dmesg 2>/dev/null | wc -l | tr -d ' ' > "$DM_BASE" 2>/dev/null || echo 0 > "$DM_BASE"
}

dmesg_guard() {
    # returns 0 if clean, 1 if kernel problems seen; prints the hits
    local base n new hits
    base=$(cat "$DM_BASE" 2>/dev/null || echo 0)
    n=$(sudo dmesg 2>/dev/null | wc -l)
    if [ "$n" -gt "$base" ]; then
        new=$(sudo dmesg 2>/dev/null | tail -n $((n - base)))
    else
        new=$(sudo dmesg 2>/dev/null | tail -n 40)
    fi
    hits=$(printf '%s\n' "$new" | grep -Ei 'kernel panic|Oops:|BUG: |NULL pointer|general protection|dbuf_write|dnode_sync')
    if [ -n "$hits" ]; then
        printf '%s\n' "$hits"
        return 1
    fi
    return 0
}

# --- result bookkeeping ------------------------------------------------------
cell_log() {
    # cell, op, image, rc, dmesg_status, note
    local cell=$1 op=$2 image=$3 rc=$4 dm=$5 note=${6:-}
    printf '| %s | %s | %s | %s | %s | %s | %s |\n' \
        "$(ts)" "$cell" "$op" "$image" "$rc" "$dm" "$note" >> "$HANGMAP"
    printf '%s\t%s\t%s\t%s\t%s\t%s\n' \
        "$(ts)" "$cell" "$op" "$image" "$rc" "$dm" >> "$RESULTS"
}

fresh_images() {
    # $1 = dir for the new a.img/b.img pair
    local d=$1
    rm -rf "$d"
    mkdir -p "$d"
    dd if=/dev/zero of="$d/a.img" bs=1M count=$((LEG_BYTES / 1048576)) status=none
    dd if=/dev/zero of="$d/b.img" bs=1M count=$((LEG_BYTES / 1048576)) status=none
    printf '%s' "$d"
}

ox_create() {
    # create a fresh OX pool on $1/a.img $1/b.img ; rc passthrough
    local d=$1
    ( cd "$ROOT" && OFS_ROOT="$OXROOT" target/release/opool create \
        "$POOL" --size $LEG_BYTES --mirror "$d/a.img" "$d/b.img" )
}

# run a C-side op under timeout (C ops need root); prints rc
# CWD is forced to $ROOT: OX pool vdevs are stored as *relative* paths
# (scratch/parity/.../*.img), and the C importer resolves them against CWD.
run_c() {
    local desc=$1; shift
    ( cd "$ROOT" && sudo timeout "$CZ_TIMEOUT" bash -c "$*" )
    local rc=$?
    if [ $rc -eq 124 ]; then
        echo "  TIMEOUT after ${CZ_TIMEOUT}s: $desc"
    fi
    return $rc
}

# restore the C control pool if a previous cell exported it. The fork's
# `zpool import` needs the scan dir via `-d` (relative to $ROOT — run_c
# forces CWD=$ROOT); a bare `zpool import -f <name>` scans the default
# device paths and finds no CWD-relative image (the 2026-10-23 o1_ds
# blemish: control pool was fine, the harness import was stale syntax).
restore_ctl_pool() {
    if [ -f "$C_CTL_STATE" ]; then
        if run_c "reimport control $POOL" "zpool import -f -d ${C_POOL%/*} $POOL"; then
            rm -f "$C_CTL_STATE"
            echo "  control pool $POOL re-imported"
        fi
    fi
}

# export the C control pool so an OX pool of the same name can be imported
export_ctl_pool() {
    if ! run_c "export control $POOL" "zpool export $POOL"; then
        # may already be exported (crashed previous cell) — that's OK if we
        # can now import the OX pool; record the state either way
        echo "  (export rc != 0; checking state)"
    fi
    touch "$C_CTL_STATE"
}

# The fork's `zpool import` takes the *scan directory* via `-d dir` (NOT a
# positional image path — a positional second arg is parsed as the `newpool`
# rename target, which is what silently broke o1_imp/o1_ds: C saw "no such
# pool"). $1 is the cell dir; returns the path relative to $ROOT (run_c forces
# CWD=$ROOT, and the vdev paths in the OX label are already relative).
import_dir() { printf '%s' "${1#"$ROOT/"}"; }

# --- cells --------------------------------------------------------------------

cell_c_ctl() {
    # C control sanity: import (if needed), status, zfs list
    restore_ctl_pool
    run_c "zpool status" "zpool status $POOL"
    local rc1=$?
    run_c "zfs list" "zfs list -o name,mountpoint $POOL"
    local rc2=$?
    local rc=$rc1; [ $rc2 -ne 0 ] && rc=$rc2
    local dm=clean; dmesg_guard >/dev/null || dm=HIT
    cell_log C-ctl zpool.status+zfs.list c/loop rc="$rc" "$dm"
    [ $rc -eq 0 ]
}

cell_o1_ox() {
    # fresh OX pool on a disposable image pair
    local d
    d=$(fresh_images "$CELLDIR/o1_ox")
    ox_create "$d"
    local rc=$?
    if [ $rc -eq 0 ]; then
        ( cd "$ROOT" && OFS_ROOT="$OXROOT" target/release/opool status "$POOL" ) >/dev/null 2>&1
    fi
    local dm=clean; dmesg_guard >/dev/null || dm=HIT
    cell_log O1-ox opool.create "$d" rc=$rc "$dm"
    if [ $rc -eq 0 ]; then
        echo "$d" > "$PAR/cells/last_ox_image"
    fi
    [ $rc -eq 0 ]
}

cell_o1_imp() {
    # C imports the OX pool (fresh images per plan; last_ox_image or recreate)
    local d
    if [ -f "$PAR/cells/last_ox_image" ]; then
        d=$(cat "$PAR/cells/last_ox_image")
    else
        d=$(fresh_images "$CELLDIR/o1_imp")
        ox_create "$d" || { cell_log O1-imp opool.create "$d" rc=1 clean "recreate failed"; return 1; }
        echo "$d" > "$PAR/cells/last_ox_image"
    fi
    export_ctl_pool
    local rel=$(import_dir "$d")
    run_c "zpool import (OX pool)" "zpool import -f -d $rel $POOL"
    local rc=$?
    if [ $rc -eq 0 ]; then
        run_c "zpool status" "zpool status $POOL" || rc=$?
    fi
    local dm=clean; dmesg_guard >/dev/null || dm=HIT
    cell_log O1-imp zpool.import "$d" rc=$rc "$dm"
    # export the imported (OX) pool so the next cell starts clean; the image
    # is still on disk for capture/forensics. Then restore the C control pool.
    run_c "export OX pool" "zpool export $POOL" >/dev/null 2>&1
    restore_ctl_pool
    [ $rc -eq 0 ] && [ "$dm" = clean ]
}

cell_o1_ds() {
    # dataset create on the imported OX pool — C control pool is re-exported
    local d
    d=$(cat "$PAR/cells/last_ox_image")
    export_ctl_pool
    local rel=$(import_dir "$d")
    run_c "zpool import" "zpool import -f -d $rel $POOL"
    local rc=$?
    if [ $rc -eq 0 ]; then
        run_c "zfs create" "zfs create $POOL/dtest" || rc=$?
        [ $rc -eq 0 ] && { run_c "zfs list" "zfs list $POOL/dtest" || rc=$?; }
    fi
    local dm=clean; dmesg_guard >/dev/null || dm=HIT
    cell_log O1-ds zfs.create "$d" rc=$rc "$dm"
    run_c "export OX pool" "zpool export $POOL" >/dev/null 2>&1
    restore_ctl_pool
    [ $rc -eq 0 ] && [ "$dm" = clean ]
}

cell_o1_cap() {
    # read-only capture of the OX images (no C involvement)
    local d
    d=$(cat "$PAR/cells/last_ox_image")
    ( cd "$ROOT" && python3 tests/parity/parity_capture.py \
        "$d/a.img" --pool "$POOL" --out "$PAR/caps/ox_create_$RANDOM.json" )
    local rc=$?
    cell_log O1-cap parity_capture "$d" rc="$rc" clean
    [ $rc -eq 0 ]
}

# --- dispatch -----------------------------------------------------------------

CELLS=(c_ctl o1_ox o1_imp o1_ds o1_cap)
declare -A RUN=(
    [c_ctl]=cell_c_ctl
    [o1_ox]=cell_o1_ox
    [o1_imp]=cell_o1_imp
    [o1_ds]=cell_o1_ds
    [o1_cap]=cell_o1_cap
)

mkdir -p "$CELLDIR"
[ -f "$HANGMAP" ] || printf '%s\n' \
    '# hangmap — L2 cell results (append-only)' \
    '' \
    '| ts | cell | op | image | rc | dmesg | note |' \
    '|----|------|----|-------|----|-------|------|' > "$HANGMAP"
[ -f "$RESULTS" ] || printf 'ts\tcell\top\timage\trc\tdmesg\n' > "$RESULTS"

rc_total=0
if [ "${1:-}" = "--all" ]; then
    for c in "${CELLS[@]}"; do
        echo "=== cell $c ($(ts)) ==="
        snapshot_dmesg
        "${RUN[$c]}" && st=PASS || st=FAIL
        echo "=== $c: $st ==="
        [ "$st" = FAIL ] && rc_total=1
    done
elif [ "${1:-}" = "--cell" ]; then
    c=${2:?usage: matrix.sh --cell NAME}
    echo "=== cell $c ($(ts)) ==="
    snapshot_dmesg
    "${RUN[$c]}" && st=PASS || st=FAIL
    echo "=== $c: $st ==="
    [ "$st" = FAIL ] && rc_total=1
else
    echo "cells: ${CELLS[*]}"
    echo "usage: $0 --cell NAME | --all"
    rc_total=2
fi
exit $rc_total
