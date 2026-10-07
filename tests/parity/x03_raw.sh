#!/usr/bin/env bash
# X03 — raw send → receive (harness §2 / K6-12): `--raw` (data-only, the raw
# feature set) onto a same-pool target; assert the *received state* (file
# md5s), never stream-byte equality.
#
# The oxide branch now drives a real `ofs send --raw` / `ofs receive` (K6-12):
# the emitter advertises the unencrypted raw feature set (C `setup_featureflags`
# for `rawok` on an unencrypted dataset) and the receiver accepts it (every bit
# is within the supported mask).  The replicate half (the C compound stream) is
# a separate row — X05.
#
# Cross-backend (both directions) is a documented SKIP at the K8a gate —
# see run.sh `run_cross` (ZPL dnode/bonus layout divergence; the DMU stream is
# wire-compatible, the two ZPLs are not).
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

DS="$POOL/rdata"
RAW="$POOL/rawdst"
S="$WORK/x3-raw.stream"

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

    # C `zfs send` on a mounted live fs fails ("target is busy") — unmount first.
    run_cmd "${SUDO[@]}" zfs unmount "$DS"
    assert_rc 0 "$RC" "unmount before send"

    # --raw: data-only stream into a fresh same-pool target.
    "${SUDO[@]}" zfs send --raw "$DS" > "$S" 2> "$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "send --raw $DS > raw stream"
    [ -s "$S" ] || fail "raw send produced an empty stream"

    OUT=$("${SUDO[@]}" zfs receive "$RAW" < "$S" 2> "$WORK/err.txt")
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "receive the raw stream into a fresh $RAW"
    MP_RAW="$ALTROOT/$RAW"
    assert_eq "raw: a.bin parity" "$(md5of "$WORK/ref4k.bin")" "$(md5of "$MP_RAW/a.bin")"
    assert_eq "raw: sparse.bin parity" "$(md5of "$WORK/sparse-ref-6k.bin")" "$(md5of "$MP_RAW/sparse.bin")"

    run_cmd "${SUDO[@]}" zfs destroy -r "$RAW"
    assert_rc 0 "$RC" "destroy -r $RAW (the @--head-- receive snapshot)"
    run_cmd "${SUDO[@]}" zfs destroy -r "$DS"
    assert_rc 0 "$RC" "destroy -r $DS"

elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    printf 'X03 [oxide]\n'

    run_cmd "$OFS" create "$DS"
    assert_rc 0 "$RC" "create $DS"
    run_cmd "$OFS" fs format "$DS" --size 64M
    assert_rc 0 "$RC" "format (create + first mount)"
    run_cmd "$OFS" fs create "$DS" a.bin
    assert_rc 0 "$RC" "create a.bin"
    run_cmd "$OFS" fs write "$DS" a.bin --file "$WORK/ref4k.bin"
    assert_rc 0 "$RC" "write a.bin (4 KiB)"
    run_cmd "$OFS" fs create "$DS" sparse.bin
    assert_rc 0 "$RC" "create sparse.bin"
    run_cmd "$OFS" fs write "$DS" sparse.bin --file "$WORK/ref2k.bin" --offset 4096
    assert_rc 0 "$RC" "write sparse.bin (2 KiB at 4 KiB)"

    # --raw: data-only stream (the unencrypted raw feature set) into a fresh
    # same-pool target.
    run_cmd "$OFS" send "$DS" --raw -o "$S"
    assert_rc 0 "$RC" "send --raw $DS -o raw stream"
    assert_eq "send is silent (stdout)" "" "$OUT"
    [ -s "$S" ] || fail "raw send produced an empty stream"

    OUT=$("$OFS" receive --target "$RAW" -i "$S" 2> "$WORK/err.txt")
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "receive the raw stream into a fresh $RAW"
    assert_eq "receive is silent (stdout)" "" "$OUT"
    assert_eq "receive is silent (stderr)" "" "$ERR"

    for name in a.bin sparse.bin; do
        "$OFS" fs read "$RAW" "$name" > "$WORK/x3-read-$name" 2> "$WORK/err.txt"
        RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "fs read $RAW/$name"
    done
    assert_eq "raw: a.bin parity" "$(md5of "$WORK/ref4k.bin")" "$(md5of "$WORK/x3-read-a.bin")"
    assert_eq "raw: sparse.bin parity" "$(md5of "$WORK/sparse-ref-6k.bin")" "$(md5of "$WORK/x3-read-sparse.bin")"

    run_cmd "$OFS" destroy "$RAW"
    assert_rc 0 "$RC" "destroy $RAW"
    run_cmd "$OFS" destroy "$DS"
    assert_rc 0 "$RC" "destroy $DS"

else
    fail "X03: unknown BACKEND $BACKEND"
fi
