#!/usr/bin/env bash
# D8 harness verification: create a C control pool NAMED ctest2 (matching the
# OX pool name) on the same 64M-mirror geometry, so the 3 name DELTAs must drop.
# Crash-safe: fresh images, `timeout 30`, dmesg scan. C-creating-its-own-pool
# ONLY — never imports the OX pool.
set -u
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)   # repo root (tests/parity/..)
PAR=$ROOT/scratch/parity
CELL=$PAR/cells/ctest2_c
POOL=ctest2
DM_BASE=$PAR/cells/.dmesg_base

ts() { date -u +%H:%M:%SZ; }

snapshot_dmesg() { sudo dmesg 2>/dev/null | wc -l | tr -d ' ' > "$DM_BASE" 2>/dev/null || echo 0 > "$DM_BASE"; }
dmesg_guard() {
    local base n new hits
    base=$(cat "$DM_BASE" 2>/dev/null || echo 0)
    n=$(sudo dmesg 2>/dev/null | wc -l)
    if [ "$n" -gt "$base" ]; then new=$(sudo dmesg 2>/dev/null | tail -n $((n-base))); else new=$(sudo dmesg 2>/dev/null | tail -n 40); fi
    hits=$(printf '%s\n' "$new" | grep -Ei 'kernel panic|Oops:|BUG: |NULL pointer|general protection|dbuf_write|dnode_sync')
    [ -n "$hits" ] && { printf '%s\n' "$hits"; return 1; }
    return 0
}

echo "=== $(ts) state before ==="
zpool status 2>&1 | head -3

echo "=== $(ts) fresh 64M images ==="
rm -rf "$CELL"; mkdir -p "$CELL"
dd if=/dev/zero of="$CELL/a.img" bs=1M count=64 status=none
dd if=/dev/zero of="$CELL/b.img" bs=1M count=64 status=none
ls -la "$CELL"

echo "=== $(ts) dmesg baseline ==="; snapshot_dmesg

echo "=== $(ts) zpool create $POOL (mirror) ==="
( cd "$ROOT" && sudo timeout 30 bash -c "zpool create $POOL mirror $CELL/a.img $CELL/b.img" )
rc=$?
echo "create rc=$rc"
if [ $rc -eq 124 ]; then echo "TIMEOUT — HANG"; exit 2; fi

echo "=== $(ts) zpool status $POOL ==="
( cd "$ROOT" && sudo timeout 30 bash -c "zpool status $POOL" )
echo "status rc=$?"

echo "=== $(ts) dmesg guard ==="
if dmesg_guard; then echo "dmesg CLEAN"; else echo "dmesg HIT"; exit 3; fi

echo "=== $(ts) zpool get -p (key props) ==="
( cd "$ROOT" && sudo timeout 30 bash -c "zpool get -p name,altname,size,ashift $POOL" )

echo "=== $(ts) OK — pool $POOL created on $CELL ==="
