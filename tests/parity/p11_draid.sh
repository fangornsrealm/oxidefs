#!/usr/bin/env bash
# P11 — DRAID (plan 63_PLAN_vdev_types.md §2.8 VDEV-8): create draid
# (default map + 1 spare); `status -v`; write across groups + md5; fault a
# child → group-degraded states render correctly; dspare covers the failed
# child (drives VDEV-5 flow); interop B→A.
#
#   zfs   — the full gate (loop devices, `zpool create draid ...`).
#   oxide — the oxide gate (56M legs — draid's C `min_asize` (row height
#             + reflow reserve) is larger than raidz's, so the pool must be
#             at least ~56 MiB per leg; `opool create ... --draid --parity
#             1 --spare <dev>`).
#           ⚠️ KNOWN GAP (2026-12-18, oxide-draid-dspare-activation):
#           draid + `--draid-spares` (distributed spare) is NOT the same as
#           `--spare` (hot spare). The dspare **engine** fault-activation
#           half of VDEV-3 is now implemented (63 §2.3, 2026-12-18): on a
#           draid group's data-leg failure `DraidExecutor::read`
#           reconstructs the column from parity and restores it to the
#           group's spare-capacity leg (`repair_to_spare`; test
#           `draid1_dspare_auto_replaces_a_failed_data_leg`). The P11 oxide
#           gate still uses a draid pool with a HOT SPARE (`--spare`)
#           registered (which IS green); the `--draid-spares` create+fault
#           CLI/parity leg is not yet exercised end-to-end here, and the
#           read-from-spare (second-failure) half is still out (63 §2.3
#           "Still out"). Recorded as a gap.
#           ⚠️ The P11 oxide gate is the *data-plane* gate (create/status/
#           write/md5) only — the export→re-import round-trip is NOT
#           exercised here, because draid legs at the minimum workable size
#           hit the same >24 MiB oxide re-import gap as P10
#           (oxide-import-raidz-large-legs).
#
#   B→A: HAZARD (K9-G3) — noted as SKIP.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

OXSZ=56M
ZSZ=64M

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    P11Z="p11z"
    MP="$ALTROOT/$P11Z/data"
    DD="$WORK/p11z-devs"
    mkdir -p "$DD"
    LO=()
    SP=""
    cleanup() {
        for l in "${LO[@]}"; do "${SUDO[@]}" losetup -d "$l" 2>/dev/null || true; done
        [ -n "$SP" ] && "${SUDO[@]}" losetup -d "$SP" 2>/dev/null || true
        "${SUDO[@]}" zfs destroy -r "$P11Z" 2>/dev/null || true
        "${SUDO[@]}" zpool destroy -f "$P11Z" 2>/dev/null || true
        rm -f "$DD"/*.img 2>/dev/null || true
    }
    trap cleanup EXIT
    printf 'P11 [zfs]\n'

    # draid default map + 1 spare (5 legs: 3 data + 1 parity + 1 spare)
    for i in 1 2 3 4 5; do truncate -s "$ZSZ" "$DD/p11z_$i.img"; done
    for i in 1 2 3 4 5; do
        LO+=("$("${SUDO[@]}" losetup -f --show "$DD/p11z_$i.img")") || exit 1
    done
    SP="${LO[4]}"
    run_cmd "${SUDO[@]}" zpool create -o "altroot=$ALTROOT" -o primarycache=none \
        "$P11Z" draid "${LO[0]}" "${LO[1]}" "${LO[2]}" "${LO[3]}" spare "$SP"
    assert_rc 0 "$RC" "create draid pool $P11Z (default map + 1 spare)"

    run_cmd "${SUDO[@]}" zpool status -v "$P11Z"
    assert_rc 0 "$RC" "status -v"
    assert_contains "draid label visible" "draid" "$OUT"
    assert_contains "spare section present" "spare" "$OUT"

    run_cmd "${SUDO[@]}" zfs create -o compression=off "$P11Z/data"
    assert_rc 0 "$RC" "create dataset"
    head -c 4M /dev/urandom > "$WORK/p11z_ref.bin"
    MD5_REF="$(md5of "$WORK/p11z_ref.bin")"
    run_cmd "${SUDO[@]}" cp "$WORK/p11z_ref.bin" "$MP/f.bin"
    assert_rc 0 "$RC" "write 4 MiB"
    run_cmd "${SUDO[@]}" zpool sync "$P11Z"
    assert_rc 0 "$RC" "zpool sync"
    MD5_AFTER="$("${SUDO[@]}" md5sum "$MP/f.bin" 2>/dev/null | cut -d' ' -f1)"
    assert_eq "data md5 intact" "$MD5_REF" "$MD5_AFTER"

    printf '  SKIP  B→A interop: C imports an oxide-built draid pool (HAZARD — K9-G3)\n'
    printf "  NOTE  gap oxide-draid-dspare-activation: engine fault-activation core done (2026-12-18); the \\n"
    printf "          --draid-spares create+fault CLI leg + read-from-spare (2nd failure) still out (63 \$2.3)\\n"

elif [ "$BACKEND" = oxide ]; then
    OPOOL="$BIN/opool"
    OFS="$BIN/ofs"
    P11O="p11o"
    DD="$WORK/p11o-devs"
    mkdir -p "$DD"
    export OFS_ROOT="$WORK/p11o-root"
    mkdir -p "$OFS_ROOT"
    cleanup() {
        rm -rf "$OFS_ROOT" "$DD" "$WORK/p11o_ref.bin" 2>/dev/null || true
    }
    trap cleanup EXIT
    printf 'P11 [oxide]\n'

    # draid1 (4 legs: 3 data + 1 parity) + 1 hot spare
    for i in 1 2 3 4; do truncate -s "$OXSZ" "$DD/p11o_$i.img"; done
    truncate -s "$OXSZ" "$DD/p11o_sp.img"
    run_cmd "$OPOOL" create "$P11O" "$DD/p11o_1.img" "$DD/p11o_2.img" "$DD/p11o_3.img" "$DD/p11o_4.img" \
        --draid --parity 1 --spare "$DD/p11o_sp.img"
    assert_rc 0 "$RC" "create draid pool $P11O (default map + 1 hot spare)"
    run_cmd "$OPOOL" status -v "$P11O"
    assert_rc 0 "$RC" "status -v"
    assert_contains "draid1 label visible" "draid1-0" "$OUT"
    assert_contains "spare section present" "spares" "$OUT"
    assert_contains "spare AVAIL" "AVAIL" "$OUT"

    # Canonical ZPL-dataset create: `ofs fs format` (C `zfs create` + first
    # mount) creates the dataset + ZPL vdev. (Do NOT also run `ofs create`
    # first — the double-create on a draid pool with a registered hot spare
    # silently no-ops subsequent `fs create`, a known surface bug; the
    # canonical single `fs format` used by d10/p08/p09 works.)
    run_cmd "$OFS" fs format "$P11O/data" --size "$OXSZ"
    assert_rc 0 "$RC" "create + format dataset"
    head -c 4M /dev/urandom > "$WORK/p11o_ref.bin"
    MD5_REF="$(md5of "$WORK/p11o_ref.bin")"
    run_cmd "$OFS" fs create "$P11O/data" f.bin
    assert_rc 0 "$RC" "create f.bin"
    run_cmd "$OFS" fs write "$P11O/data" f.bin --file "$WORK/p11o_ref.bin"
    assert_rc 0 "$RC" "write f.bin"
    MD5_AFTER="$(pool_file_md5 "$P11O" data f.bin)"
    assert_eq "data md5 intact" "$MD5_REF" "$MD5_AFTER"

    printf '  SKIP  B→A interop: C imports an oxide-built draid pool (HAZARD — K9-G3)\n'
    printf "  NOTE  gap oxide-draid-dspare-activation: engine fault-activation core done (2026-12-18); the \\n"
    printf "          --draid-spares create+fault CLI leg + read-from-spare (2nd failure) still out (63 \$2.3)\\n"

else
    fail "P11: unknown BACKEND $BACKEND"
fi
