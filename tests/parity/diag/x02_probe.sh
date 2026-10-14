#!/usr/bin/env bash
# X02 flake probe (diagnostic, not part of the gate).
#
# Sequence A (current test): replicate base receive into a fresh dst, then
#   the -i delta receive onto that dst (the ETXTBSY-prone gate).
# Sequence B (alternative):  same base, then clone src@s1 -> dstc, then the
#   -i delta receive onto the *clone* (probe whether the gate can fire at all).
#
# Both on a fresh scratch pool per attempt. Counts successes/refusals.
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

attempt_A() {
    local CP="$TANK/idst"
    $S zfs send --replicate "$SNAP" > "$WORK/base.stream" 2>/dev/null
    $S zfs receive "$CP" < "$WORK/base.stream" 2>/dev/null
    $S zfs send -i "$SNAP" "$DS" > "$WORK/delta.stream" 2>/dev/null
    if $S zfs receive "$CP" < "$WORK/delta.stream" 2> "$WORK/err.txt"; then
        echo "A: OK   b=$(md5sum $ALTROOT/$CP/b.bin 2>/dev/null | cut -d' ' -f1)"
    else
        echo "A: REFUSED: $(cat "$WORK/err.txt")"
    fi
}

attempt_B() {
    local CP="$TANK/idst"
    $S zfs clone "$SNAP" "$CP"
    $S zfs send -i "$SNAP" "$DS" > "$WORK/delta.stream" 2>/dev/null
    if $S zfs receive "$CP" < "$WORK/delta.stream" 2> "$WORK/err.txt"; then
        echo "B: OK   b=$(md5sum $ALTROOT/$CP/b.bin 2>/dev/null | cut -d' ' -f1)"
    else
        echo "B: REFUSED: $(cat "$WORK/err.txt")"
    fi
}

for seq in A B; do
    echo "== sequence $seq (6 attempts, fresh pool each) =="
    for i in 1 2 3 4 5 6; do
        setup || { echo "setup failed"; continue; }
        if [ "$seq" = A ]; then attempt_A; else attempt_B; fi
    done
done
teardown
rm -rf "$ALTROOT"
