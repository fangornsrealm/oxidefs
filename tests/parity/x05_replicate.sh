#!/usr/bin/env bash
# X05 — replicate send → receive (harness §2 / K6-13): `--replicate` (compound
# stream: the from-snapshot + received state) onto a fresh same-pool target;
# assert the *received state* (list + md5s), never stream-byte equality.
#
# `--replicate` must carry a `@snap` anchor (without one C refuses:
# "Unsupported flag with filesystem or bookmark").  The oxide branch is a
# documented SKIP: the engine has no compound-stream (replicate) send (K6-13);
# the CLI pins the refusal instead.  The raw half is a separate, passing row —
# X03.
#
# Cross-backend (both directions) is a documented SKIP at the K8a gate —
# see run.sh `run_cross`.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

DS="$POOL/rcopy"
REP="$POOL/repcopy"
SNAP="$DS@s1"
S="$WORK/x5-rep.stream"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    MP="$ALTROOT/$DS"
    printf 'X05 [zfs]\n'

    run_cmd "${SUDO[@]}" zfs create "$DS"
    assert_rc 0 "$RC" "create $DS"
    run_cmd "${SUDO[@]}" cp "$WORK/ref4k.bin" "$MP/a.bin"
    assert_rc 0 "$RC" "write a.bin (4 KiB)"
    run_cmd "${SUDO[@]}" dd if="$WORK/sparse-ref-6k.bin" of="$MP/sparse.bin" bs=512 status=none
    assert_rc 0 "$RC" "write sparse.bin (4 KiB hole + 2 KiB)"
    run_cmd "${SUDO[@]}" zfs snapshot "$SNAP"
    assert_rc 0 "$RC" "snapshot $SNAP"
    run_cmd "${SUDO[@]}" zfs unmount "$DS"
    assert_rc 0 "$RC" "unmount before send"

    # --replicate: compound stream (from-snapshot anchored) into a fresh
    # same-pool target; the snapshot travels with the stream.
    "${SUDO[@]}" zfs send --replicate "$SNAP" > "$S" 2> "$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "send --replicate $SNAP > replicate stream"
    [ -s "$S" ] || fail "replicate send produced an empty stream"

    OUT=$("${SUDO[@]}" zfs receive "$REP" < "$S" 2> "$WORK/err.txt")
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "receive the replicate stream into a fresh $REP"
    MP_REP="$ALTROOT/$REP"
    assert_eq "replicate: a.bin parity" "$(md5of "$WORK/ref4k.bin")" "$(md5of "$MP_REP/a.bin")"
    assert_eq "replicate: sparse.bin parity" "$(md5of "$WORK/sparse-ref-6k.bin")" "$(md5of "$MP_REP/sparse.bin")"
    run_cmd "${SUDO[@]}" zfs list -o name,type -t snapshot "$REP"
    assert_rc 0 "$RC" "list the target's snapshots"
    LIST_OUT="$(printf '%s\n' "$OUT" | sed -e 's/[[:space:]]\{1,\}/ /g')"
    assert_contains "the replicate carried $SNAP (renamed under $REP)" "$REP@s1 snapshot" "$LIST_OUT"

    run_cmd "${SUDO[@]}" zfs destroy -r "$REP"
    assert_rc 0 "$RC" "destroy -r $REP (the @--head-- snapshots)"
    run_cmd "${SUDO[@]}" zfs destroy -r "$DS"
    assert_rc 0 "$RC" "destroy -r $DS (with its $SNAP)"

elif [ "$BACKEND" = oxide ]; then
    printf 'X05 [oxide]\n'
    skip 'engine replicate (compound-stream) send not implemented (K6-13); the CLI pins the refusal (cannot send ... replicate send is not supported yet)'

else
    fail "X05: unknown BACKEND $BACKEND"
fi
