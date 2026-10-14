#!/usr/bin/env bash
# X02 — AGGRESSIVE dirty-context repro for the delta-receive flake.
#
# Goal: capture the *exact* refusal wording of the flaky step
# (`zfs receive idst < delta`) under the harsher conditions the harness
# context produces (large ARC / memory pressure + background sync activity),
# so the fix is designed from the observed error, not a hypothesis.
#
# Each attempt: fresh pool, base replicate-receive (establishes the anchor),
# then the delta receive run under concurrent memory pressure + sync spam.
# On a refused delta receive we print the exact stderr and keep going.
#
#   x02_repro_aggressive.sh [N]
set -u
N="${1:-8}"
S=sudo
TANK="x02repro"
ALTROOT=/tmp/x02repro-alt
WORK=/tmp/x02repro-work
DEV=$WORK/vdev.img
MEMHOG=/tmp/x02repro-memhog
SYNCER=/tmp/x02repro-syncer
REF4K=$WORK/ref4k.bin
REF2K=$WORK/ref2k.bin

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
    pkill -f "$MEMHOG" 2>/dev/null || true
    pkill -f "$SYNCER" 2>/dev/null || true
    $S zfs destroy -r "$TANK" 2>/dev/null || true
    $S zpool destroy "$TANK" 2>/dev/null || true
    detach_retry "$DEV" || true
    rm -f "$DEV" "$MEMHOG" "$SYNCER"; rm -rf "$ALTROOT"
}
trap cleanup EXIT
cleanup
mkdir -p "$ALTROOT" "$WORK"
dd if=/dev/zero of="$DEV" bs=1M count=256 status=none
# Reference files (deterministic content, like the harness lib).
head -c 4096 /dev/urandom > "$REF4K"
head -c 2048 /dev/urandom > "$REF2K"

# Memory hog: hold ~2.5 GiB (a big chunk of the ~19 GiB free) to pressure the
# ARC / page cache so dmu_objset open + arc_read in the receive path are more
# likely to hit allocation pressure.
cat > "$MEMHOG" <<'EOF'
#!/usr/bin/env python3
import time, sys
n = int(sys.argv[1]) if len(sys.argv) > 1 else 2560  # MiB
blocks = [bytearray(1 << 20) for _ in range(n)]
for b in blocks:
    b[0] = 1
t0 = time.time()
while time.time() - t0 < 60:
    for b in blocks:
        b[1] = 0
    time.sleep(0.05)
EOF

# Sync spammer: fire sync(1) in a tight loop for the receive window.
cat > "$SYNCER" <<'EOF'
#!/usr/bin/env bash
end=$((SECONDS + 12))
while [ $SECONDS -lt $end ]; do sync; done
EOF

PASS=0; REFUSED=0; OTHERFAIL=0; LASTERR=""
for i in $(seq 1 "$N"); do
    echo "══ attempt $i/$N ══"
    $S zfs destroy -r "$TANK" 2>/dev/null || true
    $S zpool destroy "$TANK" 2>/dev/null || true
    detach_retry "$DEV" || true
    LO="$($S losetup -f --show "$DEV")" || { echo "  losetup failed"; continue; }
    $S zpool create -o altroot="$ALTROOT" "$TANK" "$LO" || { echo "  pool create failed"; continue; }

    DS="$TANK/isrc"; CP="$TANK/idst"; SNAP="$DS@s1"
    MP="$ALTROOT/$DS"
    $S zfs create "$DS" || { echo "  ds create failed"; continue; }
    $S cp "$REF4K" "$MP/a.bin"
    $S zfs snapshot "$SNAP" || { echo "  snapshot failed"; continue; }
    $S cp "$REF2K" "$MP/b.bin"
    sync
    $S zfs unmount "$DS" 2>/dev/null || true

    # Base replicate receive (establishes the anchor).
    if ! $S zfs send --replicate "$SNAP" > "$WORK/base.stream" 2>"$WORK/e"; then
        echo "  BASE SEND FAILED: $(cat $WORK/e)"; continue
    fi
    if ! $S zfs receive "$CP" < "$WORK/base.stream" 2>"$WORK/e"; then
        echo "  BASE RECV FAILED: $(cat $WORK/e)"; continue
    fi

    # Delta stream.
    if ! $S zfs send -i "$SNAP" "$DS" > "$WORK/delta.stream" 2>"$WORK/e"; then
        echo "  DELTA SEND FAILED: $(cat $WORK/e)"; continue
    fi

    # The flaky step, under memory pressure + sync spam.
    python3 "$MEMHOG" 2560 & HOGPID=$!
    SECONDS=0 bash "$SYNCER" & SYNCPID=$!
    sleep 1
    if $S zfs receive "$CP" < "$WORK/delta.stream" 2>"$WORK/e"; then
        kill "$HOGPID" "$SYNCPID" 2>/dev/null
        PASS=$((PASS+1)); echo "  → DELTA RECV OK"
    else
        kill "$HOGPID" "$SYNCPID" 2>/dev/null
        LASTERR="$(cat "$WORK/e")"
        if printf '%s' "$LASTERR" | grep -qi 'modified since\|ETXTBSY'; then
            REFUSED=$((REFUSED+1)); echo "  → REFUSED(ETXTBSY): $LASTERR"
        elif printf '%s' "$LASTERR" | grep -qi 'does not match incremental'; then
            REFUSED=$((REFUSED+1)); echo "  → REFUSED(anchor): $LASTERR"
        else
            OTHERFAIL=$((OTHERFAIL+1)); echo "  → OTHER: $LASTERR"
        fi
    fi
    # Verify state on success (catch silent no-ops).
    if [ -f "$ALTROOT/$CP/b.bin" ]; then
        A=$(md5sum <"$ALTROOT/$CP/a.bin" | cut -d' ' -f1)
        B=$(md5sum <"$ALTROOT/$CP/b.bin" | cut -d' ' -f1)
        RA=$(md5sum <"$REF4K" | cut -d' ' -f1)
        RB=$(md5sum <"$REF2K" | cut -d' ' -f1)
        [ "$A" = "$RA" ] && [ "$B" = "$RB" ] || echo "  STATE MISMATCH a=$A/$RA b=$B/$RB"
    fi
done
echo "════ SUMMARY: pass=$PASS refused=$REFUSED other=$OTHERFAIL of $N"
[ -n "$LASTERR" ] && echo "last error: $LASTERR"
