#!/usr/bin/env bash
# D04 — mount / unmount + I/O (harness §2): `mount`; write 4 KiB + sparse
# + rename + rm + mkdir; `umount`; md5 match. The reference payloads come
# from the shared workdir (run.sh), so both backends store the same bytes
# and the read-back md5s are checked against the same references.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    MP="$ALTROOT/$POOL/data"
    printf 'D04 [zfs]\n'

    run_cmd "${SUDO[@]}" zfs create "$POOL/data"
    assert_rc 0 "$RC" "create $POOL/data (auto-mounted under the altroot)"

    # write 4 KiB
    run_cmd "${SUDO[@]}" cp "$WORK/ref4k.bin" "$MP/a.bin"
    assert_rc 0 "$RC" "write 4 KiB"

    # sparse: 1 MiB file, 2 KiB of data at offset 4 KiB, holes elsewhere
    run_cmd "${SUDO[@]}" truncate -s 1M "$MP/sparse.bin"
    assert_rc 0 "$RC" "sparse (truncate to 1 MiB)"
    run_cmd "${SUDO[@]}" dd if="$WORK/ref2k.bin" of="$MP/sparse.bin" bs=1024 count=2 seek=4 conv=notrunc status=none
    assert_rc 0 "$RC" "sparse (2 KiB at 4 KiB)"

    # rename + rm + mkdir
    run_cmd "${SUDO[@]}" mv "$MP/a.bin" "$MP/renamed.bin"
    assert_rc 0 "$RC" "rename"
    run_cmd "${SUDO[@]}" touch "$MP/del.bin"
    assert_rc 0 "$RC" "create removable file"
    run_cmd "${SUDO[@]}" rm "$MP/del.bin"
    assert_rc 0 "$RC" "rm"
    run_cmd "${SUDO[@]}" mkdir "$MP/newdir"
    assert_rc 0 "$RC" "mkdir"

    # umount / remount / md5 match
    run_cmd md5sum "$MP/renamed.bin" "$MP/sparse.bin"
    assert_rc 0 "$RC" "md5 before unmount"
    MD5_BEFORE="$OUT"
    run_cmd "${SUDO[@]}" zfs unmount "$MP"
    assert_rc 0 "$RC" "unmount"
    run_cmd "${SUDO[@]}" zfs mount "$POOL/data"
    assert_rc 0 "$RC" "remount"
    run_cmd md5sum "$MP/renamed.bin" "$MP/sparse.bin"
    assert_rc 0 "$RC" "md5 after remount"
    assert_eq "md5 match across umount/mount" "$MD5_BEFORE" "$OUT"

    # content parity against the shared references (the holes read as zeros)
    run_cmd md5sum "$MP/renamed.bin"
    assert_eq "4 KiB content parity (vs reference)" "$(md5of "$WORK/ref4k.bin")" "${OUT%% *}"
    run_cmd md5sum "$MP/sparse.bin"
    assert_eq "sparse content parity (hole reads as zeros)" "$(md5of "$WORK/sparse-ref-1m.bin")" "${OUT%% *}"

    run_cmd "${SUDO[@]}" zfs destroy "$POOL/data"
    assert_rc 0 "$RC" "destroy $POOL/data"

elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    DS="$POOL/data"
    printf 'D04 [oxide]\n'

    run_cmd "$OFS" create "$DS"
    assert_rc 0 "$RC" "create $DS"
    # mount surface: `ofs fs format` is C `zfs create` + first mount
    run_cmd "$OFS" fs format "$DS" --size 64M
    assert_rc 0 "$RC" "format (create + first mount)"

    # write 4 KiB
    run_cmd "$OFS" fs create "$DS" a.bin
    assert_rc 0 "$RC" "create a.bin"
    run_cmd "$OFS" fs write "$DS" a.bin --file "$WORK/ref4k.bin"
    assert_rc 0 "$RC" "write 4 KiB"

    # sparse: 2 KiB of data at offset 4 KiB, the hole before it
    run_cmd "$OFS" fs create "$DS" sparse.bin
    assert_rc 0 "$RC" "create sparse.bin"
    run_cmd "$OFS" fs write "$DS" sparse.bin --file "$WORK/ref2k.bin" --offset 4096
    assert_rc 0 "$RC" "sparse (2 KiB at 4 KiB)"

    # rename + rm + mkdir
    run_cmd "$OFS" fs mv "$DS" a.bin renamed.bin
    assert_rc 0 "$RC" "rename"
    run_cmd "$OFS" fs create "$DS" del.bin
    assert_rc 0 "$RC" "create removable file"
    run_cmd "$OFS" fs rm "$DS" del.bin
    assert_rc 0 "$RC" "rm"
    run_cmd "$OFS" fs mkdir "$DS" newdir
    assert_rc 0 "$RC" "mkdir"
    run_cmd "$OFS" fs ls "$DS" /
    assert_rc 0 "$RC" "ls"
    assert_eq "ls after the mutations" \
        "newdir
renamed.bin
sparse.bin" "$OUT"

    # umount/remount cycle: every `ofs fs` invocation is a fresh mount, so
    # the read-backs below are the cross-mount md5 match.
    "$OFS" fs read "$DS" renamed.bin > "$WORK/oxide-renamed.bin" 2>"$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "read renamed.bin (mount 1)"
    "$OFS" fs read "$DS" sparse.bin > "$WORK/oxide-sparse.bin" 2>"$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "read sparse.bin (mount 1)"
    assert_eq "4 KiB content parity (vs reference)" "$(md5of "$WORK/ref4k.bin")" "$(md5of "$WORK/oxide-renamed.bin")"
    assert_eq "sparse content parity (hole reads as zeros)" "$(md5of "$WORK/sparse-ref-6k.bin")" "$(md5of "$WORK/oxide-sparse.bin")"
    "$OFS" fs read "$DS" renamed.bin > "$WORK/oxide-renamed2.bin" 2>"$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "read renamed.bin (mount 2)"
    assert_eq "md5 match across umount/mount" "$(md5of "$WORK/oxide-renamed.bin")" "$(md5of "$WORK/oxide-renamed2.bin")"

    run_cmd "$OFS" destroy "$DS"
    assert_rc 0 "$RC" "destroy $DS"

else
    fail "D04: unknown BACKEND $BACKEND"
fi
