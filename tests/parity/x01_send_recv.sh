#!/usr/bin/env bash
# X01 — full send → receive (harness §2 / K6-12): the same payload set on
# both backends; `send` to a stream file; `receive` into a fresh target;
# then assert the *received state* — a normalized `list` table + file md5s
# (the stream-equivalence rule: never stream-byte equality).
#
# Cross-backend (both directions) is a documented SKIP at the K8a gate —
# see run.sh `run_cross` (ZPL dnode/bonus layout divergence; the DMU stream
# is wire-compatible, the two ZPLs are not).
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

DS="$POOL/sdata"
CP="$POOL/scopy"
S="$WORK/x1-full.stream"

# The 4 MiB payload (shared; generated once in the workdir).
[ -f "$WORK/x1-4m.bin" ] || head -c 4M /dev/urandom > "$WORK/x1-4m.bin"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    MP="$ALTROOT/$DS"
    printf 'X01 [zfs]\n'

    run_cmd "${SUDO[@]}" zfs create "$DS"
    assert_rc 0 "$RC" "create $DS"
    run_cmd "${SUDO[@]}" cp "$WORK/ref4k.bin" "$MP/a.bin"
    assert_rc 0 "$RC" "write a.bin (4 KiB)"
    run_cmd "${SUDO[@]}" cp "$WORK/x1-4m.bin" "$MP/d.bin"
    assert_rc 0 "$RC" "write d.bin (4 MiB)"
    run_cmd "${SUDO[@]}" dd if="$WORK/sparse-ref-6k.bin" of="$MP/sparse.bin" bs=512 status=none
    assert_rc 0 "$RC" "write sparse.bin (4 KiB hole + 2 KiB)"

    # C `zfs send` on a mounted live fs fails ("target is busy") — unmount first.
    run_cmd "${SUDO[@]}" zfs unmount "$DS"
    assert_rc 0 "$RC" "unmount before send"

    "${SUDO[@]}" zfs send "$DS" > "$S" 2> "$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "send $DS > stream"
    [ -s "$S" ] || fail "send produced an empty stream"

    OUT=$("${SUDO[@]}" zfs receive "$CP" < "$S" 2> "$WORK/err.txt")
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "receive the stream into a fresh $CP"
    assert_eq "receive is silent (stdout)" "" "$OUT"
    assert_eq "receive is silent (stderr)" "" "$ERR"

    # Received state: the normalized list table (the d02 mask set).
    # (d02 mask set; the dataset names are digit-free because the mask
    # swallows digit+letter runs, and `zfs list` / `ofs list` sort by name.)
    run_cmd "${SUDO[@]}" zfs list -o name,type,used,available,mountpoint,origin "$DS" "$CP"
    assert_rc 0 "$RC" "list $DS $CP"
    NORM_OUT="$(printf '%s\n' "$OUT" \
        | sed -e "s|${ALTROOT:-}/|/|" \
        -e 's/[0-9][0-9.]*[KMGTPE]*B\?/N/g' \
        -e 's/[[:space:]]\{1,\}/ /g')"
    EXPECTED="NAME TYPE USED AVAIL MOUNTPOINT ORIGIN
$CP filesystem N N /$CP -
$DS filesystem N N /$DS -"
    assert_eq "normalized list table (state parity)" "$EXPECTED" "$NORM_OUT"

    MP_COPY="$ALTROOT/$CP"
    assert_eq "a.bin content parity" "$(md5of "$WORK/ref4k.bin")" "$(md5of "$MP_COPY/a.bin")"
    assert_eq "d.bin content parity" "$(md5of "$WORK/x1-4m.bin")" "$(md5of "$MP_COPY/d.bin")"
    assert_eq "sparse.bin content parity" "$(md5of "$WORK/sparse-ref-6k.bin")" "$(md5of "$MP_COPY/sparse.bin")"

    run_cmd "${SUDO[@]}" zfs destroy -r "$CP"
    assert_rc 0 "$RC" "destroy -r $CP (the @--head-- receive snapshot)"
    run_cmd "${SUDO[@]}" zfs destroy "$DS"
    assert_rc 0 "$RC" "destroy $DS"

elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    printf 'X01 [oxide]\n'

    run_cmd "$OFS" create "$DS"
    assert_rc 0 "$RC" "create $DS"
    run_cmd "$OFS" fs format "$DS" --size 64M
    assert_rc 0 "$RC" "format (create + first mount)"
    run_cmd "$OFS" fs create "$DS" a.bin
    assert_rc 0 "$RC" "create a.bin"
    run_cmd "$OFS" fs write "$DS" a.bin --file "$WORK/ref4k.bin"
    assert_rc 0 "$RC" "write a.bin (4 KiB)"
    run_cmd "$OFS" fs create "$DS" d.bin
    assert_rc 0 "$RC" "create d.bin"
    run_cmd "$OFS" fs write "$DS" d.bin --file "$WORK/x1-4m.bin"
    assert_rc 0 "$RC" "write d.bin (4 MiB)"
    run_cmd "$OFS" fs create "$DS" sparse.bin
    assert_rc 0 "$RC" "create sparse.bin"
    run_cmd "$OFS" fs write "$DS" sparse.bin --file "$WORK/ref2k.bin" --offset 4096
    assert_rc 0 "$RC" "write sparse.bin (2 KiB at 4 KiB)"

    run_cmd "$OFS" send "$DS" -o "$S"
    assert_rc 0 "$RC" "send $DS -o stream"
    assert_eq "send is silent (stdout)" "" "$OUT"
    [ -s "$S" ] || fail "send produced an empty stream"

    OUT=$("$OFS" receive --target "$CP" -i "$S" 2> "$WORK/err.txt")
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "receive the stream into a fresh $CP"
    assert_eq "receive is silent (stdout)" "" "$OUT"
    assert_eq "receive is silent (stderr)" "" "$ERR"

    # Received state: the normalized list table (the d02 mask set).
    # (d02 mask set; the dataset names are digit-free because the mask
    # swallows digit+letter runs, and `zfs list` / `ofs list` sort by name.)
    run_cmd "$OFS" list -o name,type,used,available,mountpoint,origin "$DS" "$CP"
    assert_rc 0 "$RC" "list $DS $CP"
    NORM_OUT="$(printf '%s\n' "$OUT" \
        | sed -e 's/[0-9][0-9.]*[KMGTPE]*B\?/N/g' \
        -e 's/[[:space:]]\{1,\}/ /g')"
    EXPECTED="NAME TYPE USED AVAIL MOUNTPOINT ORIGIN
$CP filesystem N N /$CP -
$DS filesystem N N /$DS -"
    assert_eq "normalized list table (state parity)" "$EXPECTED" "$NORM_OUT"

    for name in a.bin d.bin sparse.bin; do
        "$OFS" fs read "$CP" "$name" > "$WORK/x1-read-$name" 2> "$WORK/err.txt"
        RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "fs read $CP/$name"
    done
    assert_eq "a.bin content parity" "$(md5of "$WORK/ref4k.bin")" "$(md5of "$WORK/x1-read-a.bin")"
    assert_eq "d.bin content parity" "$(md5of "$WORK/x1-4m.bin")" "$(md5of "$WORK/x1-read-d.bin")"
    assert_eq "sparse.bin content parity" "$(md5of "$WORK/sparse-ref-6k.bin")" "$(md5of "$WORK/x1-read-sparse.bin")"

    run_cmd "$OFS" destroy "$CP"
    assert_rc 0 "$RC" "destroy $CP"
    run_cmd "$OFS" destroy "$DS"
    assert_rc 0 "$RC" "destroy $DS"

else
    fail "X01: unknown BACKEND $BACKEND"
fi
