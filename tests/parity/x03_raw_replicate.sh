#!/usr/bin/env bash
# X03 — raw / replicate send → receive (harness §2 / K6-12): `--raw`
# (data-only, no snapshot/property bookkeeping) and `--replicate` (compound:
# the from-snapshot + received state) onto same-pool targets; assert the
# received state (list + md5s), never stream-byte equality.
#
# `--replicate` must carry a `@snap` anchor (without one C refuses:
# "Unsupported flag with filesystem or bookmark").  The oxide branch is a
# documented SKIP: the engine has no raw/replicate send (K6-13/K5); the
# CLI pins the refusals instead.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

DS="$POOL/rdata"
RAW="$POOL/rawdst"
REP="$POOL/repcopy"
SNAP="$DS@s1"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    MP="$ALTROOT/$DS"
    printf 'X03 [zfs]\n'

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

    # --raw: data-only stream into a fresh same-pool target.
    "${SUDO[@]}" zfs send --raw "$DS" > "$WORK/x3-raw.stream" 2> "$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "send --raw $DS > raw stream"
    [ -s "$WORK/x3-raw.stream" ] || fail "raw send produced an empty stream"

    OUT=$("${SUDO[@]}" zfs receive "$RAW" < "$WORK/x3-raw.stream" 2> "$WORK/err.txt")
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "receive the raw stream into a fresh $RAW"
    MP_RAW="$ALTROOT/$RAW"
    assert_eq "raw: a.bin parity" "$(md5of "$WORK/ref4k.bin")" "$(md5of "$MP_RAW/a.bin")"
    assert_eq "raw: sparse.bin parity" "$(md5of "$WORK/sparse-ref-6k.bin")" "$(md5of "$MP_RAW/sparse.bin")"
    run_cmd "${SUDO[@]}" zfs destroy -r "$RAW"
    assert_rc 0 "$RC" "destroy -r $RAW (the @--head-- receive snapshot)"

    # --replicate: compound stream (from-snapshot anchored) into a fresh
    # same-pool target; the snapshot travels with the stream.
    "${SUDO[@]}" zfs send --replicate "$SNAP" > "$WORK/x3-rep.stream" 2> "$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "send --replicate $SNAP > replicate stream"
    [ -s "$WORK/x3-rep.stream" ] || fail "replicate send produced an empty stream"

    OUT=$("${SUDO[@]}" zfs receive "$REP" < "$WORK/x3-rep.stream" 2> "$WORK/err.txt")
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
    printf 'X03 [oxide]\n'
    skip 'engine raw/replicate send not implemented (K6-13/K5); the CLI pins the refusals (cannot send ... raw send is not supported yet / cannot send ... replicate send is not supported yet)'

else
    fail "X03: unknown BACKEND $BACKEND"
fi
