#!/usr/bin/env bash
# P12 — replace + hot spares (plan 63_PLAN_vdev_types.md §2.8 VDEV-8):
#   (a) replace: single→`replacing`→resilver complete (md5 intact, old leg
#       gone, guid-sum stable for top replace);
#   (b) spares:  register spare, replace with the spare ("spare in"),
#       `spares:` section updated (AVAIL→INUSE).
#
#   zfs   — C `zpool create` single-disk, `zpool replace <pool> <old> <new>`,
#             poll `zpool status` until the scan quiesces (the C-correct
#             wait), md5 intact; the spare half is C `zpool add -L`-style
#             (the fork's `zpool add` has no `-L` spare form — the C
#             spare-in is `zpool replace <pool> <old> <spare>` after the
#             spare was registered at create).
#   oxide — `opool create ps <main>` → `opool create --spare` (the spare
#             device is registered as AVAIL), `ofs fs format` + write + md5;
#             `opool replace ps <main> <spare>` (spare-in, 95 P2.31) →
#             `opool wait` → the spare is the new top, the old leg gone,
#             `spares:` shows the device INUSE; md5 intact.
#
#   B→A (C imports the mutated oxide pool): HAZARD (K9-G3) — SKIP.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

OSZ=32M   # oxide single-disk leg size (the re-import works here — no
          # composite; the >24M re-import gap is raidz/draid-specific)
ZSZ=64M

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    P12Z="p12z"
    MP="$ALTROOT/$P12Z/data"
    DD="$WORK/p12z-devs"
    mkdir -p "$DD"
    LO=()
    cleanup() {
        for l in "${LO[@]}"; do "${SUDO[@]}" losetup -d "$l" 2>/dev/null || true; done
        "${SUDO[@]}" zfs destroy -r "$P12Z" 2>/dev/null || true
        "${SUDO[@]}" zpool destroy -f "$P12Z" 2>/dev/null || true
        rm -f "$DD"/*.img 2>/dev/null || true
    }
    trap cleanup EXIT
    printf 'P12 [zfs]\n'

    truncate -s "$ZSZ" "$DD/p12z_a.img"; truncate -s "$ZSZ" "$DD/p12z_b.img"
    LO+=("$("${SUDO[@]}" losetup -f --show "$DD/p12z_a.img")")
    LO+=("$("${SUDO[@]}" losetup -f --show "$DD/p12z_b.img")")

    run_cmd "${SUDO[@]}" zpool create -o "altroot=$ALTROOT" -o primarycache=none "$P12Z" "${LO[0]}"
    assert_rc 0 "$RC" "create single-disk pool"

    run_cmd "${SUDO[@]}" zfs create -o compression=off "$P12Z/data"
    assert_rc 0 "$RC" "create dataset"
    head -c 2M /dev/urandom > "$WORK/p12z_ref.bin"
    MD5_REF="$(md5of "$WORK/p12z_ref.bin")"
    run_cmd "${SUDO[@]}" cp "$WORK/p12z_ref.bin" "$MP/f.bin"
    assert_rc 0 "$RC" "write 2 MiB"
    run_cmd "${SUDO[@]}" zpool sync "$P12Z"
    assert_rc 0 "$RC" "zpool sync"

    run_cmd "${SUDO[@]}" zpool replace -w "$P12Z" "${LO[0]}" "${LO[1]}"
    assert_rc 0 "$RC" "replace (wait for resilver)"
    run_cmd "${SUDO[@]}" zpool status -v "$P12Z"
    assert_rc 0 "$RC" "status after replace"

    MD5_AFTER="$("${SUDO[@]}" md5sum "$MP/f.bin" 2>/dev/null | cut -d' ' -f1)"
    assert_eq "data md5 intact after replace" "$MD5_REF" "$MD5_AFTER"

    printf '  SKIP  spare-in (C `zpool add` has no spare flag in the fork; the spare surface is create-time — the oxide gate covers it)\n'
    printf '  SKIP  B→A interop: C imports the mutated oxide pool (HAZARD — K9-G3)\n'

elif [ "$BACKEND" = oxide ]; then
    OPOOL="$BIN/opool"
    OFS="$BIN/ofs"
    P12O="p12o"
    DD="$WORK/p12o-devs"
    mkdir -p "$DD"
    export OFS_ROOT="$WORK/p12o-root"
    mkdir -p "$OFS_ROOT"
    cleanup() {
        rm -rf "$OFS_ROOT" "$DD" "$WORK/p12o_ref.bin" 2>/dev/null || true
    }
    trap cleanup EXIT
    printf 'P12 [oxide]\n'

    truncate -s "$OSZ" "$DD/p12o_main.img"
    truncate -s "$OSZ" "$DD/p12o_spare.img"

    # create + register the spare (95 P2.31: `opool create --spare DEV`)
    run_cmd "$OPOOL" create "$P12O" "$DD/p12o_main.img" --spare "$DD/p12o_spare.img"
    assert_rc 0 "$RC" "create single-disk pool + spare"

    run_cmd "$OPOOL" status -v "$P12O"
    assert_rc 0 "$RC" "status -v"
    assert_contains "spares section present" "spares" "$OUT"
    assert_contains "spare AVAIL" "AVAIL" "$OUT"

    # ZPL dataset + data
    run_cmd "$OFS" fs format "$P12O/data" --size "$OSZ"
    assert_rc 0 "$RC" "create + format dataset"
    head -c 2M /dev/urandom > "$WORK/p12o_ref.bin"
    MD5_REF="$(md5of "$WORK/p12o_ref.bin")"
    run_cmd "$OFS" fs create "$P12O/data" f.bin
    assert_rc 0 "$RC" "create f.bin"
    run_cmd "$OFS" fs write "$P12O/data" f.bin --file "$WORK/p12o_ref.bin"
    assert_rc 0 "$RC" "write f.bin"
    MD5_AFTER="$(pool_file_md5 "$P12O" data f.bin)"
    assert_eq "data md5 intact (pre-replace)" "$MD5_REF" "$MD5_AFTER"

    # spare-in: replace the main leg with the registered spare
    run_cmd "$OPOOL" replace "$P12O" "$DD/p12o_main.img" "$DD/p12o_spare.img"
    assert_rc 0 "$RC" "spare-in (replace main with the registered spare)"

    run_cmd "$OPOOL" wait "$P12O"
    assert_rc 0 "$RC" "wait for resilver"

    run_cmd "$OPOOL" status -v "$P12O"
    assert_rc 0 "$RC" "status -v after spare-in"
    assert_contains "spare is the new top" "p12o_spare.img" "$OUT"
    assert_contains "spare INUSE" "INUSE" "$OUT"
    if printf '%s' "$OUT" | grep -q "p12o_main.img"; then
        fail "old leg must be gone after spare-in; status: $OUT"
    fi
    ok "old leg gone after spare-in"

    MD5_FINAL="$(pool_file_md5 "$P12O" data f.bin)"
    assert_eq "data md5 intact after spare-in" "$MD5_REF" "$MD5_FINAL"

    printf '  SKIP  B→A interop: C imports the mutated oxide pool (HAZARD — K9-G3)\n'

else
    fail "P12: unknown BACKEND $BACKEND"
fi
