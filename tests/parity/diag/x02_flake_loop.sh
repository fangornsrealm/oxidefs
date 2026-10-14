#!/usr/bin/env bash
# X02 flake reproduction driver.
#
# Builds a "harness-like" dirty context (a shared pool with dataset/snapshot
# churn, mirroring what D01–S08/X01 leave behind), then loop-runs either the
# pinned test (x02_incremental.sh) or the bare probe (x02_probe.sh) N times.
#
#   x02_flake_loop.sh <pinned|bare> [N]
set -u
MODE="${1:-pinned}"
N="${2:-6}"
S=sudo
TANK="paritytank"
ALTROOT=/tmp/x02loop-alt
WORK=/tmp/x02loop-work
DEV=$WORK/vdev.img

# zpool destroy can return before the last txg has fully quiesced, so the
# detach can hit EBUSY; and the by-FILE losetup -d is unreliable in the
# presence of other loop devices (observed: ENOTTY/ENOENT while the device
# is verifiably attached). So: resolve the loop device from the file (-j),
# detach by device, no-op when the file is not attached (the startup path),
# bounded retry (30 s) for the EBUSY window, and treat ENOTTY as success
# (the kernel already auto-cleared the loop via AUTOCLEAR when the last zfs
# fd closed).
detach_retry() {
    local dev="$1" lo i out
    lo="$($S losetup -j "$dev" 2>/dev/null | head -n1 | cut -d: -f1)"
    [ -n "$lo" ] || return 0
    for i in $(seq 1 30); do
        if out=$($S losetup -d "$lo" 2>&1); then
            return 0
        fi
        case "$out" in
            *"Inappropriate ioctl"*) return 0 ;; # kernel already auto-cleared
        esac
        sync
        sleep 1
    done
    return 1
}

cleanup() {
    $S zfs destroy -r "$TANK" 2>/dev/null || true
    $S zpool destroy "$TANK" 2>/dev/null || true
    detach_retry "$DEV" || true
    rm -f "$DEV"; rm -rf "$ALTROOT"
}
cleanup
mkdir -p "$ALTROOT" "$WORK"
dd if=/dev/zero of="$DEV" bs=1M count=256 status=none
LO="$($S losetup -f --show "$DEV")"
$S zpool create -o altroot="$ALTROOT" "$TANK" "$LO"

# Dataset/snapshot churn (the D/S harness dirt): create, snapshot, destroy.
for i in 1 2 3 4; do
    $S zfs create "$TANK/d$i"
    $S zfs snapshot "$TANK/d$i@s$i"
    $S zfs destroy -r "$TANK/d$i"
done
# A send/recv cycle (X01 dirt).
$S zfs create "$TANK/src"
$S dd if=/dev/urandom of="$ALTROOT/$TANK/src/f" bs=1k count=256 status=none
$S zfs snapshot "$TANK/src@s1"
$S zfs send "$TANK/src@s1" > "$WORK/base.stream" 2>/dev/null
$S zfs receive "$TANK/dst" < "$WORK/base.stream" 2>/dev/null
$S zfs destroy -r "$TANK/src" "$TANK/dst" 2>/dev/null || true

echo "dirty context ready: $TANK (churn done), zfs_txg_timeout=$(cat /sys/module/zfs/parameters/zfs_txg_timeout)"
export ALTROOT="$ALTROOT" POOL="$TANK"
PASS=0; FAIL=0
for i in $(seq 1 "$N"); do
    echo "── attempt $i/$N ($MODE) ──"
    if [ "$MODE" = pinned ]; then
        OUT=$(SUDO_CMD=sudo BACKEND=zfs bash tests/parity/x02_incremental.sh 2>&1)
    else
        OUT=$(bash tests/parity/diag/x02_probe.sh 2>&1 | grep -E '^(A|B):')
    fi
    RC=$?
    if [ "$RC" -eq 0 ]; then
        PASS=$((PASS+1)); echo "  → PASS"
    else
        FAIL=$((FAIL+1)); echo "  → FAIL (rc=$RC)"; printf '%s\n' "$OUT" | tail -8
    fi
done
echo "SUMMARY: $MODE pass=$PASS fail=$FAIL of $N"
cleanup
