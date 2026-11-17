#!/usr/bin/env bash
# S09 — snapshot COW acceptance gate (K5 I1 + I2, 14.17 §4): modify the origin
# AFTER a snapshot, then clone — the head must see the NEW bytes (COW'd out,
# the snapshot's copy preserved) and the clone must see the SNAPSHOT'S frozen
# bytes (C `zfs clone` of a snapshot is a point-in-time view).
#
#   zfs   : both halves are C's native COW/clone semantics — the leg is the
#           oracle the oxide side chases.
#   oxide : I1's COW half (head sees B, A preserved on the head's vdev) plus
#           I2's shared-objset clone half (the clone's data objects are
#           `sync_clone`d onto the head's holder — a true point-in-time view).
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

ORIGIN="$POOL/plainds"
SNAP="$ORIGIN@s1"
CLONE="$POOL/cl1"

# COW payloads: identical size, different bytes (shared workdir, so both
# backends store the same references).
head -c 4096 /dev/urandom > "$WORK/k5s09-a.bin"
head -c 4096 /dev/urandom > "$WORK/k5s09-b.bin"

# cleanup — destroy in dependency order (the clone holds the origin's
# blocks; the origin may hold the snapshot's clone ref).
cleanup() {
    if [ "$BACKEND" = zfs ]; then
        local S=( $SUDO_CMD )
        "${S[@]}" zfs destroy "$CLONE" 2>/dev/null
        "${S[@]}" zfs destroy "$SNAP" 2>/dev/null
        "${S[@]}" zfs destroy "$ORIGIN" 2>/dev/null
    else
        "$BIN/ofs" destroy "$CLONE" 2>/dev/null
        "$BIN/ofs" destroy "$SNAP" 2>/dev/null
        "$BIN/ofs" destroy "$ORIGIN" 2>/dev/null
    fi
}

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    MP="$ALTROOT/$ORIGIN"
    printf 'S09 [zfs]\n'

    run_cmd "${SUDO[@]}" zfs create "$ORIGIN"
    assert_rc 0 "$RC" "create $ORIGIN"
    run_cmd "${SUDO[@]}" cp "$WORK/k5s09-a.bin" "$MP/f"
    assert_rc 0 "$RC" "write payload A"
    run_cmd "${SUDO[@]}" zfs snapshot "$SNAP"
    assert_rc 0 "$RC" "snapshot $SNAP"

    # Modify the origin AFTER the snapshot.
    run_cmd "${SUDO[@]}" cp "$WORK/k5s09-b.bin" "$MP/f"
    assert_rc 0 "$RC" "overwrite f with payload B"
    run_cmd "${SUDO[@]}" md5sum "$MP/f"
    assert_eq "head sees the new bytes (COW)" "$(md5of "$WORK/k5s09-b.bin")" "${OUT%% *}"

    # Clone the snapshot: a point-in-time view of the snapshot's data.
    run_cmd "${SUDO[@]}" zfs clone "$SNAP" "$CLONE"
    assert_rc 0 "$RC" "clone $SNAP -> $CLONE"
    run_cmd "${SUDO[@]}" md5sum "$ALTROOT/$CLONE/f"
    assert_eq "clone sees the SNAPSHOT's data" "$(md5of "$WORK/k5s09-a.bin")" "${OUT%% *}"
    run_cmd "${SUDO[@]}" md5sum "$MP/f"
    assert_eq "origin unchanged by the clone read" "$(md5of "$WORK/k5s09-b.bin")" "${OUT%% *}"

    cleanup

elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    printf 'S09 [oxide]\n'

    run_cmd "$OFS" create "$ORIGIN"
    assert_rc 0 "$RC" "create $ORIGIN"
    run_cmd "$OFS" fs format "$ORIGIN" --size 64M
    assert_rc 0 "$RC" "format $ORIGIN"
    run_cmd "$OFS" fs create "$ORIGIN" f
    assert_rc 0 "$RC" "create f"
    run_cmd "$OFS" fs write "$ORIGIN" f --file "$WORK/k5s09-a.bin"
    assert_rc 0 "$RC" "write payload A"
    run_cmd "$OFS" snapshot "$SNAP"
    assert_rc 0 "$RC" "snapshot $SNAP"

    # Modify the origin AFTER the snapshot (each `ofs fs` call is a fresh
    # mount).
    run_cmd "$OFS" fs write "$ORIGIN" f --file "$WORK/k5s09-b.bin"
    assert_rc 0 "$RC" "overwrite f with payload B"
    "$OFS" fs read "$ORIGIN" f > "$WORK/k5s09-head.bin" 2>"$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "read origin f"
    assert_eq "head sees the new bytes (COW)" "$(md5of "$WORK/k5s09-b.bin")" "$(md5of "$WORK/k5s09-head.bin")"

    # Clone the snapshot: it must be a point-in-time view of the snapshot.
    run_cmd "$OFS" clone "$SNAP" "$CLONE"
    assert_rc 0 "$RC" "clone $SNAP -> $CLONE"
    "$OFS" fs read "$CLONE" f > "$WORK/k5s09-clone.bin" 2>"$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "read clone f"

    assert_eq "clone sees the SNAPSHOT's data" "$(md5of "$WORK/k5s09-a.bin")" "$(md5of "$WORK/k5s09-clone.bin")"
    "$OFS" fs read "$ORIGIN" f > "$WORK/k5s09-head2.bin" 2>"$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "read origin f (post-clone)"
    assert_eq "origin unchanged by the clone read" "$(md5of "$WORK/k5s09-b.bin")" "$(md5of "$WORK/k5s09-head2.bin")"

    cleanup

else
    fail "S09: unknown BACKEND $BACKEND"
fi
