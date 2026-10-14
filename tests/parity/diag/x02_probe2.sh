#!/usr/bin/env bash
# X02 flake probe #2 — is a forced global sync(2) the split agent?
#
# Same sequence A as x02_probe.sh, but a background `sync` spawner fires
# every 0.2s for the duration of the base (replicate) receive. If the
# delta receive starts getting refused, forced syncs arm the gate.
# Also: print zfs_txg_timeout before/after to see the current cadence.
set -u
S=sudo
TANK="x02probe"
ALTROOT=/tmp/x02probe-alt
WORK=/tmp/x02probe-work
DEV=$WORK/x02.img
DS="$TANK/isrc"
SNAP="$DS@s1"
MP="$ALTROOT/$DS"

mkdir -p "$ALTROOT" "$WORK"
head -c 4096 /dev/urandom > "$WORK/a.bin"
head -c 2048 /dev/urandom > "$WORK/b.bin"
echo "zfs_txg_timeout = $(cat /sys/module/zfs/parameters/zfs_txg_timeout)"

# zpool destroy can return before the last txg has fully quiesced, so the
# detach can hit EBUSY; and the by-FILE losetup -d is unreliable in the
# presence of other loop devices (observed: ENOTTY/ENOENT while the device
# is verifiably attached). So: resolve the loop device from the file (-j),
# detach by device, no-op when the file is not attached (the setup path),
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

teardown() {
    $S zfs destroy -r "$TANK" 2>/dev/null || true
    $S zpool destroy "$TANK" 2>/dev/null || true
    detach_retry "$DEV" || true
    rm -f "$DEV"
}

setup() {
    teardown
    dd if=/dev/zero of="$DEV" bs=1M count=64 status=none
    LO="$($S losetup -f --show "$DEV")"
    $S zpool create -o altroot="$ALTROOT" "$TANK" "$LO"
    $S zfs create "$DS"
    $S cp "$WORK/a.bin" "$MP/a.bin"
    $S zfs snapshot "$SNAP"
    $S cp "$WORK/b.bin" "$MP/b.bin"
    sync
    $S zfs unmount "$DS"
}

for mode in quiet noisy; do
    echo "== mode: $mode (6 attempts) =="
    for i in 1 2 3 4 5 6; do
        setup || { echo "setup failed"; continue; }
        CP="$TANK/idst"
        $S zfs send --replicate "$SNAP" > "$WORK/base.stream" 2>/dev/null
        $S zfs send -i "$SNAP" "$DS" > "$WORK/delta.stream" 2>/dev/null
        SYNC_PID=""
        if [ "$mode" = noisy ]; then
            ( for j in 1 2 3 4 5 6 7 8 9 10; do sync; sleep 0.2; done ) &
            SYNC_PID=$!
        fi
        if $S zfs receive "$CP" < "$WORK/base.stream" 2> "$WORK/err.txt"; then
            [ -n "$SYNC_PID" ] && wait "$SYNC_PID" 2>/dev/null
            if $S zfs receive "$CP" < "$WORK/delta.stream" 2> "$WORK/err2.txt"; then
                echo "  OK"
            else
                echo "  DELTA REFUSED: $(cat "$WORK/err2.txt")"
            fi
        else
            [ -n "$SYNC_PID" ] && wait "$SYNC_PID" 2>/dev/null
            echo "  BASE REFUSED: $(cat "$WORK/err.txt")"
        fi
    done
done
teardown
rm -rf "$ALTROOT"
