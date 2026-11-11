#!/usr/bin/env bash
# P07 — pool scrub (plan §2.10 / gate §4): corrupt a mirror leg's data region
# and verify `zpool scrub` repairs it from the good copy (`repaired <size>`
# goes 0B → nonzero, the corrupt leg's CKSUM counter rises, data md5 intact),
# then a second scrub is clean (`repaired 0B`).
#
# zfs: the full corruption→repair gate (deterministic via primarycache=none,
#       which keeps the data out of the ARC so the scrub reads the corrupted
#       on-disk bytes — see note below).
# oxide: the full corruption→repair gate (corrupt ONE confirmed allocated data
#        block on leg A, `opool scrub -w` repairs it from leg B — the block is
#        byte-identical to leg B's good copy again, data md5 intact — then a
#        second scrub is clean). The data region is interleaved with free
#        space (scrub only rewrites allocated blocks), so the gate verifies
#        the single block rather than a whole region. The `scan:` block is
#        in-memory (K7-D6) and not visible to a separate `opool status`, so
#        the repair is verified from the durable backing file.
#
# NOTE on the ARC: a ZFS scrub's raw read is served from the ARC when the
# block is cached there, which MASKS an on-disk corruption (the ARC still
# holds the good bytes). Verified live (2026-10-01): warm ARC → `repaired 0B`;
# cold ARC → `repaired <size>` + CKSUM>0. `primarycache=none` on the dataset
# keeps the data blocks out of the ARC, so the scrub reliably reads the
# corrupted disk bytes — deterministic, and no global ARC manipulation needed.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    P7="p07z"
    MP="$ALTROOT/$P7/data"
    DEV_A="$WORK/p07z_a.img"
    DEV_B="$WORK/p07z_b.img"
    LO_A=""; LO_B=""
    cleanup_p7() {
        [ -n "$LO_A" ] && "${SUDO[@]}" losetup -d "$LO_A" 2>/dev/null || true
        [ -n "$LO_B" ] && "${SUDO[@]}" losetup -d "$LO_B" 2>/dev/null || true
        "${SUDO[@]}" zfs destroy -r "$P7/data" 2>/dev/null || true
        "${SUDO[@]}" zpool destroy "$P7" 2>/dev/null || true
        rm -f "$DEV_A" "$DEV_B" "$WORK/p07z_ref.bin" 2>/dev/null || true
    }
    trap cleanup_p7 EXIT
    printf 'P07 [zfs]\n'

    # Scratch mirror pool (the shared $POOL is a single vdev — no second leg
    # to repair from). Fresh 64MiB backing files.
    dd if=/dev/zero of="$DEV_A" bs=1M count=64 status=none
    dd if=/dev/zero of="$DEV_B" bs=1M count=64 status=none
    LO_A="$("${SUDO[@]}" losetup -f --show "$DEV_A")" || exit 1
    LO_B="$("${SUDO[@]}" losetup -f --show "$DEV_B")" || exit 1
    run_cmd "${SUDO[@]}" zpool create -o altroot="$ALTROOT" "$P7" mirror "$LO_A" "$LO_B"
    assert_rc 0 "$RC" "create mirror pool $P7"

    run_cmd "${SUDO[@]}" zfs create "$P7/data"
    assert_rc 0 "$RC" "create $P7/data"
    # Keep the data out of the ARC so the scrub reads the corrupted disk bytes
    # (see note at top). Without this the warm ARC masks the corruption and
    # the scrub reports `repaired 0B`.
    run_cmd "${SUDO[@]}" zfs set primarycache=none "$P7/data"
    assert_rc 0 "$RC" "primarycache=none (keep data out of the ARC)"

    # Write a 4 MiB data file (allocated data blocks — the repairable region).
    head -c 4M /dev/urandom > "$WORK/p07z_ref.bin"
    MD5_REF="$(md5of "$WORK/p07z_ref.bin")"
    run_cmd "${SUDO[@]}" cp "$WORK/p07z_ref.bin" "$MP/file.bin"
    assert_rc 0 "$RC" "write 4 MiB file"
    run_cmd "${SUDO[@]}" zpool sync "$P7"
    assert_rc 0 "$RC" "zpool sync (flush to disk)"

    # Corrupt a data region on leg A (leg B stays the good repair source).
    corrupt_leg "$LO_A" 1 58
    "${SUDO[@]}" sync 2>/dev/null || sync
    ok "corrupted a data region on leg $(basename "$LO_A")"

    # Scrub must repair the corrupt leg from the good copy.
    run_cmd "${SUDO[@]}" zpool scrub -w "$P7"
    assert_rc 0 "$RC" "scrub -w (repair)"
    run_cmd "${SUDO[@]}" zpool status "$P7"
    assert_contains "scan block present" "scan:" "$OUT"
    # The signal is `repaired <size>` going nonzero (NOT "N errors > 0" — a
    # successful repair of a mirror reports "0 errors", zero *unrecoverable*
    # errors). `repaired_size` pulls the size token; `scan_line` is the full
    # line for the failure message.
    RS="$(repaired_size "$OUT")"
    [ -n "$RS" ] && [ "$RS" != "0B" ] || fail "expected a nonzero repaired size, got: $(scan_line "$OUT")"
    ok "scrub repaired a nonzero size ($RS)"

    # The corrupt leg's CKSUM counter rose (cumulative error counter).
    run_cmd "${SUDO[@]}" zpool status -v "$P7"
    LEG="$(basename "$LO_A")"
    CKSUM="$(leg_cksum "$OUT" "$LEG")"
    if [ -n "$CKSUM" ] && [ "$CKSUM" -gt 0 ] 2>/dev/null; then
        ok "corrupt leg CKSUM counter > 0 (CKSUM=$CKSUM)"
    else
        fail "corrupt leg CKSUM not > 0 (got: ${CKSUM:-none})"
    fi

    # Data is intact (the mirror read the good copy / the repair restored it).
    MD5_AFTER="$("${SUDO[@]}" md5sum "$MP/file.bin" 2>/dev/null | cut -d' ' -f1)"
    assert_eq "data md5 intact after repair" "$MD5_REF" "$MD5_AFTER"

    # A second scrub is clean: `repaired 0B`.
    run_cmd "${SUDO[@]}" zpool scrub -w "$P7"
    assert_rc 0 "$RC" "second scrub -w (clean)"
    run_cmd "${SUDO[@]}" zpool status "$P7"
    SCAN2="$(scan_line "$OUT")"
    assert_contains "second scrub repaired 0B (clean)" "repaired 0B" "$SCAN2"

elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    OPOOL="$BIN/opool"
    P7O="p07o"
    DEV_A="$WORK/p07o_a.img"
    DEV_B="$WORK/p07o_b.img"
    # Dedicated scratch engine root: the oxide engine's `destroy -f` on a
    # formatted SPA dataset panics (K7: metaslab reclaim) and corrupts the
    # root registry, so we do NOT call `opool destroy` — run.sh's teardown
    # wipes this root with `rm -rf`.
    export OFS_ROOT="$WORK/p07o-root"
    mkdir -p "$OFS_ROOT"
    cleanup_p7o() {
        rm -rf "$OFS_ROOT" 2>/dev/null || true
        rm -f "$DEV_A" "$DEV_B" "$WORK/p07o_ref.bin" "$WORK/p07o_leg.hex" 2>/dev/null || true
    }
    trap cleanup_p7o EXIT
    printf 'P07 [oxide]\n'

    truncate -s 64M "$DEV_A"; truncate -s 64M "$DEV_B"
    run_cmd "$OPOOL" create "$P7O" "$DEV_A" "$DEV_B" --mirror
    assert_rc 0 "$RC" "create SPA mirror pool $P7O"
    run_cmd "$OFS" create "$P7O/data"
    assert_rc 0 "$RC" "create $P7O/data"
    run_cmd "$OFS" fs format "$P7O/data" --size 64M
    assert_rc 0 "$RC" "format $P7O/data"
    head -c 4M /dev/urandom > "$WORK/p07o_ref.bin"
    MD5_REF="$(md5of "$WORK/p07o_ref.bin")"
    run_cmd "$OFS" fs create "$P7O/data" file.bin
    assert_rc 0 "$RC" "create file.bin"
    run_cmd "$OFS" fs write "$P7O/data" file.bin --file "$WORK/p07o_ref.bin"
    assert_rc 0 "$RC" "write file.bin"

    # The 4 MiB file data is stored verbatim on both legs past the 4 MiB
    # label. Verified layout (2026-11-10, scratch/p07diag full-leg scan,
    # 4 independent pools): the 1024 x 4 KiB blocks sit in [~4.7, ~8.9] MiB
    # at 512B-aligned (not 4K-aligned) offsets, 4 KiB stride, with a single
    # 128 KiB metadata gap near the start (the dataset's tail metadata
    # interleaves the data region). The FIRST block — the ref file's first
    # 4 KiB — always lands ~4.74 MiB, BELOW the old [6,10] MiB window
    # (that window's lower bound was the bug: it assumed the data starts
    # past 6 MiB). The byte search below therefore scans the whole leg
    # (no window assumption; one O(n) pass, negligible cost at 64 MiB). A
    # metadata block can never match the random ref prefix. Both sides are
    # hex-encoded (binary-safe; no alignment assumption). The repair is
    # durable in the backing file (K7-D6: the `scan:` block itself is
    # in-memory and not visible to a separate `opool status`).
    REFHEX="$(od -An -tx1 -v -N 4096 "$WORK/p07o_ref.bin" | tr -d ' \t\n')"
    [ -n "$REFHEX" ] || fail "could not hex-encode the ref file start"
    dd if="$DEV_A" bs=1M skip=0 count=64 2>/dev/null | od -An -tx1 -v | tr -d ' \t\n' > "$WORK/p07o_leg.hex"
    POS="$(grep -boF -- "$REFHEX" "$WORK/p07o_leg.hex" 2>/dev/null | head -n1 | cut -d: -f1)"
    [ -n "$POS" ] || fail "no file-data block (ref start) found on leg A"
    OFF=$(( POS / 2 ))
    ok "located a file-data block at offset $OFF (0x$(printf '%x' "$OFF")) on leg $(basename "$DEV_A")"

    GOOD_BLK="$(dd if="$DEV_B" bs=1 skip="$OFF" count=4096 2>/dev/null | md5sum | cut -d' ' -f1)"
    [ -n "$GOOD_BLK" ] || fail "could not read the good copy at offset $OFF on leg B"

    # Corrupt that single block on leg A (leg B stays the good repair source).
    dd if=/dev/urandom of="$DEV_A" bs=1 seek="$OFF" count=4096 conv=notrunc status=none
    sync 2>/dev/null || true
    BAD_BLK="$(dd if="$DEV_A" bs=1 skip="$OFF" count=4096 2>/dev/null | md5sum | cut -d' ' -f1)"
    [ "$BAD_BLK" != "$GOOD_BLK" ] || fail "corruption on leg A not observable at offset $OFF"
    ok "corrupted the data block at offset $OFF on leg $(basename "$DEV_A")"

    # Scrub must repair the corrupt leg from the good copy.
    run_cmd "$OPOOL" scrub "$P7O" -w
    assert_rc 0 "$RC" "scrub -w (repair)"

    # The repair is durable in the backing file: leg A's block is
    # byte-identical to leg B's good copy again (the good leg's physical
    # bytes were rewritten to the bad leg — the C `vdev_mirror_io_start`
    # repair).
    REPAIRED_BLK="$(dd if="$DEV_A" bs=1 skip="$OFF" count=4096 2>/dev/null | md5sum | cut -d' ' -f1)"
    assert_eq "leg A data block repaired to match leg B" "$GOOD_BLK" "$REPAIRED_BLK"

    # The pool is still online with both legs (a corruption that could not be
    # repaired would fault the pool).
    run_cmd "$OPOOL" status "$P7O"
    assert_rc 0 "$RC" "status after repair scrub"
    assert_contains "mirror topology intact" "mirror" "$OUT"
    assert_contains "leg A ONLINE" "$(basename "$DEV_A")" "$OUT"
    assert_contains "leg B ONLINE" "$(basename "$DEV_B")" "$OUT"

    # Data is intact (the mirror read the good copy / the repair restored it).
    MD5_AFTER="$(pool_file_md5 "$P7O" data file.bin)"
    assert_eq "data md5 intact after repair" "$MD5_REF" "$MD5_AFTER"

    # A second scrub is clean (nothing left to repair, completes rc 0).
    run_cmd "$OPOOL" scrub "$P7O" -w
    assert_rc 0 "$RC" "second scrub -w (clean)"

else
    fail "P07: unknown BACKEND $BACKEND"
fi
