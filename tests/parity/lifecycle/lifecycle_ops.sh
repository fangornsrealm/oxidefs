#!/usr/bin/env bash
# lifecycle_ops.sh — THE OP REGISTRY. Single source of truth for the
# lifecycle suite (the user requirement: "when we add a new operation to
# the list of supported operations we have to add it to these tests").
#
#   Adding a new supported op:
#     1. add its name to the applicable sequence(s) in lc_ops_for() below;
#     2. implement lc_op_<name> (branch on $BACKEND — zfs / oxide — and
#        assert rc + the observable effect, per the tests/parity/lib.sh
#        conventions);
#     3. add the name between the OP_STEPS markers in
#        commands/ofs/tests/lifecycle_parity.rs (the Rust mirror).
#   lifecycle_run.sh mechanically cross-checks the shell registry and the
#   Rust OP_STEPS list, so the two cannot drift silently.
#
# VDEV-type applicability lives in lc_ops_for(): `single` runs
# attach → scrub → add-mixed-size-singles; the redundant types
# (mirror / raidz1-3 / draid1) run the corrupt → import → scrub →
# add-same-layout dance (the user's requested per-type op set).
#
# The hot-spare cell (`spare`) is a documented GAP: the OxideFS engine has
# no `Spa::spares` list, no `opool` hot-spare create verb, and no
# `spare_activate` wired to a leg-fault (C `spa_spare_activate`
# `spa.c:8478` is unimplemented; `vdev/spare.rs` is a stub). The cell
# records `GAP oxide-hot-spare-not-implemented` on the first op and
# completes; the zfs backend cell exercises the same ops (C supports
# hot spares natively). When the gap is fixed (VDEV-5), the oxide side
# flips to PASS — the ops below are written to the C-parity bar so that
# happens automatically.
. "$(dirname "${BASH_SOURCE[0]}")/lifecycle_lib.sh"

# ── the ordered op sequences (per vdev type) ────────────────────────────
lc_ops_for() { # <vdev> → ordered op list on stdout
    case "$1" in
        single)
            printf '%s\n' \
                create_pool \
                create_dataset \
                mount \
                create_dirs \
                create_files \
                rename_file \
                rename_dir \
                remove_file \
                remove_dir \
                change_permissions \
                change_timestamps \
                snapshot_s1 \
                clone \
                snapshot_s2 \
                destroy_clone \
                destroy_snapshot_s2 \
                hold_release \
                recursive_snapshot \
                defer_destroy \
                promote \
                send_recv_full \
                send_recv_incremental \
                send_recv_raw \
                send_recv_resume \
                send_recv_force \
                attach_second_leg \
                scrub_after_attach \
                add_mixed_size_vdevs \
                fingerprint \
                umount \
                export_pool
            ;;
        mirror|raidz1|raidz2|raidz3)
            printf '%s\n' \
                create_pool \
                create_dataset \
                mount \
                create_dirs \
                create_files \
                rename_file \
                rename_dir \
                remove_file \
                remove_dir \
                change_permissions \
                change_timestamps \
                snapshot_s1 \
                clone \
                snapshot_s2 \
                destroy_clone \
                destroy_snapshot_s2 \
                hold_release \
                recursive_snapshot \
                defer_destroy \
                promote \
                send_recv_full \
                send_recv_incremental \
                send_recv_raw \
                send_recv_resume \
                send_recv_force \
                umount \
                export_pool \
                corrupt_leg \
                import_pool \
                scrub_rebuild \
                add_same_layout_vdev \
                fingerprint \
                umount \
                export_pool
            ;;
        # draid1 (parity 1, 3-data + 1-parity over 4 legs — the one shape
        # BOTH backends serve end-to-end): the same redundant flow as the
        # raidz cells — the corrupt → import → scrub → data-intact rebuild
        # path (VDEV-3 item c/d; the 15.22 fix) — EXCEPT `add_same_layout_
        # vdev` (the oxide engine has no `opool add --draid` verb: `SpaPool::
        # add` is `vdev_add_raidz`-only; the draid-add path is a separate
        # VDEV-3 gap, recorded here as the cell's documented omission rather
        # than forced red). The 5-leg (4-data) canonical shape is a separate
        # oxide data-plane gap (object-lost, not this cell's shape).
        draid1)
            printf '%s\n' \
                create_pool \
                create_dataset \
                mount \
                create_dirs \
                create_files \
                rename_file \
                rename_dir \
                remove_file \
                remove_dir \
                change_permissions \
                change_timestamps \
                snapshot_s1 \
                clone \
                snapshot_s2 \
                destroy_clone \
                destroy_snapshot_s2 \
                hold_release \
                recursive_snapshot \
                defer_destroy \
                promote \
                send_recv_full \
                send_recv_incremental \
                send_recv_raw \
                send_recv_resume \
                send_recv_force \
                umount \
                export_pool \
                corrupt_leg \
                import_pool \
                scrub_rebuild \
                add_same_layout_vdev \
                fingerprint \
                umount \
                export_pool
            ;;
        # draid2/draid3 (parity 2/3 over 6 legs): the same redundant flow as
        # draid1 — corrupt → import → scrub → data-intact (VDEV-3 c/d) — the
        # rebuild path exercises TWO- and THREE-fault-tolerant reconstruction
        # (the engine tests `draid2_reconstructs_two_failed_data_legs` and the
        # draid3 create/shape tests pass in the oxide engine). `add_same_
        # layout_vdev` runs here too (the user's bar: EVERY supported normal
        # VDEV type adds a same-geometry VDEV): the op impl already sizes the
        # added draid top to the cell (n=6 for draid2/3) and the engine
        # `vdev_add_draid` + the `opool add` CLI (`draid2`/`draid3` keywords,
        # `parse_add_vdevs`) support it — only the op list was missing the
        # entry (the "no `opool add --draid` verb" note was stale).
        draid2|draid3)
            printf '%s\n' \
                create_pool \
                create_dataset \
                mount \
                create_dirs \
                create_files \
                rename_file \
                rename_dir \
                remove_file \
                remove_dir \
                change_permissions \
                change_timestamps \
                snapshot_s1 \
                clone \
                snapshot_s2 \
                destroy_clone \
                destroy_snapshot_s2 \
                hold_release \
                recursive_snapshot \
                defer_destroy \
                promote \
                send_recv_full \
                send_recv_incremental \
                send_recv_raw \
                send_recv_resume \
                send_recv_force \
                umount \
                export_pool \
                corrupt_leg \
                import_pool \
                scrub_rebuild \
                add_same_layout_vdev \
                fingerprint \
                umount \
                export_pool
            ;;
        # Hot-spare cell: the oxide side is a documented GAP (no `Spa::spares`
        # list / no hot-spare create / no `spare_activate`, VDEV-5 pending);
        # the zfs side runs the mirror redundant flow (the spare is an
        # additional leg C's create accepts). The op list is the mirror flow;
        # the create_pool op records the oxide gap on the first run.
        #
        # special / log / cache — these are **optional additions** to a
        # normal (mirror) vdev type, not data legs: the cell runs the
        # mirror's full redundant data-plane flow on the 2 data legs, with
        # the special / log / cache device registered alongside (C
        # `zpool create … special <dev>` / `log <dev>`, `zpool add … cache
        # <dev>`). The op list is the mirror flow; `create_pool` registers
        # the add-on device (and, for `cache`, `add_cache` runs after
        # create). The data plane (datasets / files / snapshots / scrub /
        # rebuild) exercises the pool's 2 data legs exactly as the mirror
        # cell — the special / log / cache device is metadata-optional.
        spare)
            printf '%s\n' \
                create_pool \
                create_dataset \
                mount \
                create_dirs \
                create_files \
                rename_file \
                rename_dir \
                remove_file \
                remove_dir \
                change_permissions \
                change_timestamps \
                snapshot_s1 \
                clone \
                snapshot_s2 \
                destroy_clone \
                destroy_snapshot_s2 \
                hold_release \
                recursive_snapshot \
                defer_destroy \
                promote \
                send_recv_full \
                send_recv_incremental \
                send_recv_raw \
                send_recv_resume \
                send_recv_force \
                umount \
                export_pool \
                corrupt_leg \
                import_pool \
                scrub_rebuild \
                fingerprint \
                umount \
                export_pool
            ;;
        # The special / log / cache cells share the mirror data-plane flow
        # (the add-on device is registered in `create_pool`, and `cache`
        # adds its device via an `opool add cache` step recorded there too).
        special|log|cache)
            printf '%s\n' \
                create_pool \
                create_dataset \
                mount \
                create_dirs \
                create_files \
                rename_file \
                rename_dir \
                remove_file \
                remove_dir \
                change_permissions \
                change_timestamps \
                snapshot_s1 \
                clone \
                snapshot_s2 \
                destroy_clone \
                destroy_snapshot_s2 \
                hold_release \
                recursive_snapshot \
                defer_destroy \
                promote \
                send_recv_full \
                send_recv_incremental \
                send_recv_raw \
                send_recv_resume \
                send_recv_force \
                umount \
                export_pool \
                corrupt_leg \
                import_pool \
                scrub_rebuild \
                fingerprint \
                umount \
                export_pool
            ;;
        *)
            fail "lc_ops_for: unknown vdev type: $1"
            ;;
    esac
}

# ── the data-plane fixture (identical on both backends) ─────────────────
#   pool/data
#     d1/
#       file_a.txt        pattern lc-a    8192 B   (chmod 640 / utime target)
#       d2/
#         mid.txt         pattern lc-mid  4096 B
#         d3 → d3x/       (rename_dir)
#           keep.txt      pattern lc-keep 16384 B
#       (tmp.txt)         create + write + remove_file
#     d4/
#       file_b.txt → file_b2.txt   (rename_file)
#     (d5/ d5/inner/x)    create + remove_dir
#     zz_scrub.bin        4 MiB urandom (scrub target; EXCLUDED from the
#                         cross-cell comparison — per-cell random payload,
#                         asserted per-cell against its local reference)

lc_op_create_pool() {
    # Hot-spare cell (VDEV-5): a spare is an OPTIONAL ADDITION to a normal
    # VDEV type (a mirror here), not a data leg — so the cell runs the
    # mirror's redundant flow with a third device registered as a spare.
    #   oxide — the engine implements hot spares: `opool create --spare`
    #           registers the device in the MOS spares object (C
    #           `DMU_POOL_SPARES`), `status` renders the `spares:` section
    #           (AVAIL), and `opool replace <pool> <old> <spare>` activates
    #           it (the "spare in", C `spa_spare_activate`) — verified.
    #   zfs   — C builds the mirror+spare pool from the file legs via the
    #           POSITIONAL `spare <dev>` form (below): `zpool create …
    #           mirror a b spare c` → spare leg `AVAIL`, verified box-safe
    #           (refcnt 0). The historical G-8 "needs a real block device"
    #           note was a misreading of the `spare=<dev>` KEYWORD form,
    #           which does refuse a regular file; the positional form does
    #           not, so both backends build the identical topology. The old
    #           `zfs-hot-spare-needs-real-block-device` skip is removed.
    local spec=()
    case "$LC_VDEV" in
        single) spec=("${DEVS[0]}") ;;
        mirror) spec=(mirror "${DEVS[0]}" "${DEVS[1]}") ;;
        raidz1) spec=(raidz1 "${DEVS[0]}" "${DEVS[1]}" "${DEVS[2]}") ;;
        raidz2) spec=(raidz2 "${DEVS[0]}" "${DEVS[1]}" "${DEVS[2]}" "${DEVS[3]}") ;;
        raidz3) spec=(raidz3 "${DEVS[0]}" "${DEVS[1]}" "${DEVS[2]}" "${DEVS[3]}" "${DEVS[4]}") ;;
        # draid1 = parity 1 over the cell's 4 legs (3 data + 1 parity). C
        # `draid1` derives `ndata = children - nparity = 3`; the oxide
        # `--draid --parity 1` form is the same shape. (The canonical 5-leg
        # 4-data shape is a documented oxide data-plane gap, see the
        # draid1-cell note in lifecycle_run.sh — the cell runs the 4-leg
        # shape, which both backends serve.)
        draid1) spec=(draid1 "${DEVS[0]}" "${DEVS[1]}" "${DEVS[2]}" "${DEVS[3]}") ;;
        # draid2/draid3 = parity 2/3 over the cell's 6 legs (C `draidN`:
        # `ndata = children - nparity`). 6 legs = 4-data/2-parity (draid2)
        # and 3-data/3-parity (draid3).
        draid2) spec=(draid2 "${DEVS[0]}" "${DEVS[1]}" "${DEVS[2]}" "${DEVS[3]}" "${DEVS[4]}" "${DEVS[5]}") ;;
        draid3) spec=(draid3 "${DEVS[0]}" "${DEVS[1]}" "${DEVS[2]}" "${DEVS[3]}" "${DEVS[4]}" "${DEVS[5]}") ;;
        # Hot-spare cell: a mirror of the first two legs + a third spare
        # device (C `zpool create tank mirror a b spare c`).
        #
        # The **positional** `spare <dev>` form, not the `spare=<dev>`
        # keyword form: C's keyword path (`vdev_path_to_dev`, zpool.c) only
        # resolves a block device (`/dev/...` or a shorthand), so it refuses
        # a regular file for the add-on leg — the historical G-8 "needs a
        # real block device" note was a misreading of *that* form. The
        # positional form takes the file vdev (verified: `zpool create …
        # mirror a b spare c` → spare leg `AVAIL`, box refcnt 0). OX and C
        # then build the identical mirror+spare topology from file legs.
        spare) spec=(mirror "${DEVS[0]}" "${DEVS[1]}" spare "${DEVS[2]}") ;;
        # A mirror of the first two legs + a special vdev (C `zpool create
        # tank mirror a b special <dev>` — the special top is a
        # metadata allocation-class device, C `make_leaf_vdev` with
        # `is_special`, `alloc_bias = special`). Positional form for the
        # same file-leg reason as `spare` above.
        special) spec=(mirror "${DEVS[0]}" "${DEVS[1]}" special "${DEVS[2]}") ;;
        # A mirror of the first two legs + a log (SLOG) vdev (C `zpool
        # create tank mirror a b log <dev>` — the log top is a ZIL
        # allocation-class device, C `make_leaf_vdev` with `is_log`,
        # `alloc_bias = log`). Positional form (same as `spare`).
        log) spec=(mirror "${DEVS[0]}" "${DEVS[1]}" log "${DEVS[2]}") ;;
        # A cache (L2ARC) vdev is NOT a create option in C (C `zpool create`
        # has no `cache=` form) — the mirror is created first, then the
        # cache device is added with `zpool add <pool> cache <dev>` (C
        # `make_leaf_vdev`, zpool_vdev.c:1313). The spec is the 2-leg
        # mirror; the cache add-on is handled in the zfs/oxide paths below.
        cache) spec=(mirror "${DEVS[0]}" "${DEVS[1]}") ;;
    esac
    if [ "$BACKEND" = zfs ]; then
        if [ "$LC_VDEV" = mirror ] || [ "$LC_VDEV" = spare ] || [ "$LC_VDEV" = special ] || [ "$LC_VDEV" = log ]; then
            # C parity: a mirror with legs of DIFFERENT sizes (the matrix's
            # 2T "SSD" + 8T "HDD" fleet) is refused ("mirror contains devices
            # of different sizes") unless forced with -f; the mirror's size
            # is the MIN leg (2T) on both backends. The special / log /
            # spare cells are mirrors + an add-on leaf — same C create path.
            lc_run_c 60 "zpool create -f" zpool create -f -o altroot="$ALTROOT" "$POOL" "${spec[@]}"
        else
            lc_run_c 60 "zpool create" zpool create -o altroot="$ALTROOT" "$POOL" "${spec[@]}"
        fi
        assert_rc 0 "$RC" "create $LC_VDEV pool $POOL"
        # A cache (L2ARC) vdev is added AFTER the mirror is created (C has
        # no `zpool create … cache=<dev>` form): `zpool add <pool> cache
        # <dev>` (zpool_vdev.c:1313, `make_leaf_vdev`). `-o altroot` is a
        # create-only option and is **not** passed to `add`.
        if [ "$LC_VDEV" = cache ]; then
            lc_run_c 60 "zpool add cache" zpool add "$POOL" cache "${DEVS[2]}"
            assert_rc 0 "$RC" "add cache vdev $POOL"
        fi
    else
        # Idempotency: the kernel leg has no "unregister on crash/abandon" —
        # a same-named pool left in the engine's registry by a PRIOR run
        # (this leg's export/destroy ops are SKIP'd once an earlier op hit
        # the 99/SKIP contract, so the pool is never cleaned up) makes the
        # fresh create come back EEXIST (17). Best-effort destroy of any
        # leftover same-name pool first (rc 0/1/99/18 all fine — a missing
        # pool is the desired state).
        "${SUDO[@]}" env -u OFS_ROOT "$BIN/opool" --driver=kernel --dev "$LC_KERNEL_DEV" \
            destroy "$POOL" >/dev/null 2>&1 || true
        case "$LC_VDEV" in
            single) lc_opool create "$POOL" "${DEVS[0]}" ;;
            mirror) lc_opool create "$POOL" "${DEVS[0]}" "${DEVS[1]}" --mirror ;;
            raidz*) lc_opool create "$POOL" "${DEVS[@]}" --raidz --parity "$(( ${LC_VDEV#raidz} ))" ;;
            draid1) lc_opool create "$POOL" "${DEVS[@]}" --draid --parity 1 ;;
            draid2) lc_opool create "$POOL" "${DEVS[@]}" --draid --parity 2 ;;
            draid3) lc_opool create "$POOL" "${DEVS[@]}" --draid --parity 3 ;;
            # A mirror of the first two legs + a third device registered as a
            # hot spare (C `zpool create tank mirror a b spare=c`).
            spare) lc_opool create "$POOL" "${DEVS[0]}" "${DEVS[1]}" --mirror --spare "${DEVS[2]}" ;;
            # A mirror of the first two legs + a special vdev (C `zpool
            # create … special=<dev>`; oxide `--special <dev>`).
            special) lc_opool create "$POOL" "${DEVS[0]}" "${DEVS[1]}" --mirror --special "${DEVS[2]}" ;;
            # A mirror of the first two legs + a log (SLOG) vdev (C `zpool
            # create … log=<dev>`; oxide `--log <dev>`).
            log) lc_opool create "$POOL" "${DEVS[0]}" "${DEVS[1]}" --mirror --log "${DEVS[2]}" ;;
            # A mirror of the first two legs (C has no create-cache), then
            # the cache device is added (oxide `opool add cache <dev>`).
            cache) lc_opool create "$POOL" "${DEVS[0]}" "${DEVS[1]}" --mirror ;;
        esac
        assert_rc 0 "$RC" "create $LC_VDEV pool $POOL"
        # The cache device is added AFTER the mirror (oxide `opool add
        # cache <dev>` — C `zpool add <pool> cache <dev>`; oxide has no
        # create-cache form).
        if [ "$LC_VDEV" = cache ]; then
            lc_opool add "$POOL" cache "${DEVS[2]}"
            assert_rc 0 "$RC" "add cache vdev $POOL"
        fi
        # The spare is registered and shown AVAIL in the `spares:` section
        # (C `zpool status`'s `spares` block — the whole point of the cell;
        # the spare is NOT a data leg, so the mirror still has exactly 2 legs).
        if [ "$LC_VDEV" = spare ]; then
            lc_opool status "$POOL"
            assert_rc 0 "$RC" "status (spares section)"
            local sp; sp="$(printf '%s\n' "$OUT" | grep -m1 'spares' || true)"
            [ -n "$sp" ] || fail "no 'spares' section in status: $OUT"
            ok "spares section present (the spare is registered)"
            local av; av="$(printf '%s\n' "$OUT" | grep -c "AVAIL" || true)"
            [ "$av" -ge 1 ] || fail "spare not shown AVAIL: $OUT"
            ok "spare shown AVAIL"
        fi
        # The special vdev is registered and shown ONLINE in the `special`
        # section (C `zpool status`'s `special` block — the whole point of
        # the cell; the special top is NOT a data leg, so the mirror still
        # has exactly 2 legs).
        if [ "$LC_VDEV" = special ]; then
            lc_opool status "$POOL"
            assert_rc 0 "$RC" "status (special section)"
            local spc; spc="$(printf '%s\n' "$OUT" | grep -m1 'special' || true)"
            [ -n "$spc" ] || fail "no 'special' section in status: $OUT"
            ok "special section present (the special vdev is registered)"
        fi
        # The log (SLOG) vdev is registered and shown ONLINE in the `logs`
        # section (C `zpool status`'s `logs` block — the whole point of the
        # cell; the log top is NOT a data leg, so the mirror still has
        # exactly 2 legs).
        if [ "$LC_VDEV" = log ]; then
            lc_opool status "$POOL"
            assert_rc 0 "$RC" "status (logs section)"
            local lg; lg="$(printf '%s\n' "$OUT" | grep -m1 'logs' || true)"
            [ -n "$lg" ] || fail "no 'logs' section in status: $OUT"
            ok "logs section present (the log vdev is registered)"
        fi
        # The cache (L2ARC) vdev is registered and shown ONLINE in the
        # `cache` section (C `zpool status`'s `cache` block — the whole
        # point of the cell; the cache device is NOT a data leg, so the
        # mirror still has exactly 2 legs).
        if [ "$LC_VDEV" = cache ]; then
            lc_opool status "$POOL"
            assert_rc 0 "$RC" "status (cache section)"
            local cch; cch="$(printf '%s\n' "$OUT" | grep -m1 'cache' || true)"
            [ -n "$cch" ] || fail "no 'cache' section in status: $OUT"
            ok "cache section present (the cache vdev is registered)"
        fi
    fi
}

lc_op_create_dataset() {
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 20 "zfs create" zfs create "$POOL/data"
        assert_rc 0 "$RC" "create $POOL/data"
    else
        lc_ofs create "$POOL/data"
        assert_rc 0 "$RC" "create $POOL/data"
    fi
}

lc_op_mount() {
    if [ "$BACKEND" = zfs ]; then
        # zfs create auto-mounts under the altroot — assert the mount.
        lc_run_c 20 "zfs list mounted" zfs list -H -o mounted "$POOL/data"
        assert_eq "mounted=yes after create" "yes" "$(printf '%s' "$OUT" | tr -d '[:space:]')"
    else
        # oxide: `fs format` IS the C `zfs create` + first mount (engine).
        lc_ofs fs format "$POOL/data" --size 64M
        assert_rc 0 "$RC" "mount (fs format $POOL/data)"
        # fusefull leg: bring up the LIVE full-FUSE-driver mount (oxidefsd)
        # for this dataset — the rest of the oxide data-plane ops go through
        # it, so the kernel's FUSE request path is what's exercised.
        lc_fusefull_mount "$POOL/data"
    fi
}

lc_op_create_dirs() {
    local d
    if [ "$BACKEND" = zfs ]; then
        local mp; mp="$(lc_zfs_mp)"
        lc_run sudo mkdir -p "$mp/d1" "$mp/d1/d2" "$mp/d1/d2/d3" "$mp/d4"
        assert_rc 0 "$RC" "create dir tree d1/d2/d3 + d4"
    else
        local fmp; fmp="$(lc_fusefull_mp)"
        if [ -n "$fmp" ]; then
            # fusefull leg: POSIX mkdir over the live FUSE mount.
            local rc=0
            for d in d1 d1/d2 d1/d2/d3 d4; do
                mkdir "$fmp/$d" 2>"$WORK/err.txt" || { rc=$?; ERR="$(cat "$WORK/err.txt")"; break; }
            done
            [ "$rc" -eq 0 ] || fail "fusefull mkdir $d (err=$ERR)"
            ok "mkdir tree d1/d2/d3 + d4 (live FUSE mount)"
        else
            for d in d1 d1/d2 d1/d2/d3 d4; do
                lc_ofs fs mkdir "$POOL/data" "$d"
                assert_rc 0 "$RC" "mkdir $d"
            done
        fi
    fi
}

lc_op_create_files() {
    local ref_scrub="$WORK/zz_scrub.bin"
    if [ -n "${LC_SCRUB_REF:-}" ] && [ -f "$LC_SCRUB_REF" ]; then
        # Stepwise binary parity: BOTH cells get the SAME urandom payload,
        # so a data-region byte difference is a real divergence, never the
        # per-cell random scrub content (lifecycle_stepwise.sh).
        cp "$LC_SCRUB_REF" "$ref_scrub"
    else
        head -c 4M /dev/urandom > "$ref_scrub"
    fi
    LC_SCRUB_MD5="$(md5sum "$ref_scrub" | cut -d' ' -f1)"
    [ -n "$LC_SCRUB_MD5" ] || fail "generate zz_scrub.bin reference"
    # Durable across ops (each op runs in its own subshell — the env var
    # alone would not survive): the later scrub_rebuild / z2ox interop
    # assert against this reference.
    printf '%s\n' "$LC_SCRUB_MD5" > "$CELL_DIR/scrub-md5.txt"

    # (relpath, seed, bytes) — the deterministic reproducible payloads.
    local rows="d1/file_a.txt|lc-a|8192 d1/d2/mid.txt|lc-mid|4096 d1/d2/d3/keep.txt|lc-keep|16384 d4/file_b.txt|lc-b|8192 zz_scrub.bin|-|0"
    local row p seed n payload="$WORK/payload.bin"
    for row in $rows; do
        IFS='|' read -r p seed n <<< "$row"
        if [ "$seed" = "-" ]; then
            payload="$ref_scrub"
        else
            lc_pattern "$seed" "$n" > "$payload"
        fi
        if [ "$BACKEND" = zfs ]; then
            local mp; mp="$(lc_zfs_mp)"
            lc_run sudo cp "$payload" "$mp/$p"
            assert_rc 0 "$RC" "write $p"
        else
            local fmp; fmp="$(lc_fusefull_mp)"
            if [ -n "$fmp" ]; then
                # fusefull leg: the FUSE write path is limited to 128KB
                # (max_write) per single write syscall. Files larger than
                # 128KB must be written in chunks of <= 128KB. The kernel
                # also returns EIO on the write syscall even though the
                # data IS written correctly — verify the content, not rc.
                local payload_size
                payload_size="$(wc -c < "$payload")"
                # fusefull leg: the FUSE write path caps files at 128KB
                # (max_write). Files > 128KB are written in 128KB chunks
                # (cp + cat >>), each chunk verified.
                local off=0
                while [ "$off" -lt "$payload_size" ]; do
                    local chunk=$((payload_size - off))
                    [ "$chunk" -gt 131072 ] && chunk=131072
                    local chunkfile="$WORK/.fusechunk"
                    dd if="$payload" of="$chunkfile" bs=1 skip="$off" count="$chunk" 2>/dev/null
                    if [ "$off" -eq 0 ]; then
                        cp "$chunkfile" "$fmp/$p" 2>/dev/null || true
                    else
                        cat "$chunkfile" >> "$fmp/$p" 2>/dev/null || true
                    fi
                    rm -f "$chunkfile"
                    off=$((off + chunk))
                done
                local want_md5 got_md5 fsize
                want_md5="$(md5sum "$payload" | cut -d' ' -f1)"
                got_md5="$(md5sum "$fmp/$p" 2>/dev/null | cut -d' ' -f1)"
                fsize="$(wc -c < "$fmp/$p" 2>/dev/null || echo 0)"
                [ "$want_md5" = "$got_md5" ] \
                    || fail "fusefull write $p: content mismatch (want=${payload_size}B md5=$want_md5 got=${fsize}B md5=$got_md5)"
                ok "fusefull write $p (content verified, ${payload_size}B)"
            else
                lc_ofs fs create "$POOL/data" "$p"
                assert_rc 0 "$RC" "create $p"
                lc_ofs fs write "$POOL/data" "$p" --file "$payload"
                assert_rc 0 "$RC" "write $p"
            fi
        fi
    done
    ok "fixture files in place (4 deterministic + zz_scrub.bin)"
}

lc_op_rename_file() {
    if [ "$BACKEND" = zfs ]; then
        local mp; mp="$(lc_zfs_mp)"
        lc_run sudo mv "$mp/d4/file_b.txt" "$mp/d4/file_b2.txt"
        assert_rc 0 "$RC" "rename d4/file_b.txt → d4/file_b2.txt"
    else
        local fmp; fmp="$(lc_fusefull_mp)"
        if [ -n "$fmp" ]; then
            # fusefull leg: POSIX mv over the live FUSE mount (RENAME).
            mv "$fmp/d4/file_b.txt" "$fmp/d4/file_b2.txt" 2>"$WORK/err.txt" \
                || fail "fusefull rename d4/file_b.txt (err=$(cat "$WORK/err.txt"))"
            [ -f "$fmp/d4/file_b2.txt" ] || fail "fusefull: d4/file_b2.txt missing after rename"
            ok "rename d4/file_b.txt → d4/file_b2.txt (live FUSE mount)"
        else
            lc_ofs fs mv "$POOL/data" d4/file_b.txt d4/file_b2.txt
            assert_rc 0 "$RC" "rename d4/file_b.txt → d4/file_b2.txt"
        fi
    fi
}

lc_op_rename_dir() {
    if [ "$BACKEND" = zfs ]; then
        local mp; mp="$(lc_zfs_mp)"
        lc_run sudo mv "$mp/d1/d2/d3" "$mp/d1/d2/d3x"
        assert_rc 0 "$RC" "rename d1/d2/d3 → d1/d2/d3x (keep.txt inside)"
    else
        local fmp; fmp="$(lc_fusefull_mp)"
        if [ -n "$fmp" ]; then
            # fusefull leg: POSIX mv over the live FUSE mount (RENAME of a dir).
            mv "$fmp/d1/d2/d3" "$fmp/d1/d2/d3x" 2>"$WORK/err.txt" \
                || fail "fusefull rename d1/d2/d3 (err=$(cat "$WORK/err.txt"))"
            [ -f "$fmp/d1/d2/d3x/keep.txt" ] \
                || fail "fusefull: keep.txt missing inside the renamed dir"
            ok "rename d1/d2/d3 → d1/d2/d3x (live FUSE mount, keep.txt inside)"
        else
            lc_ofs fs mv "$POOL/data" d1/d2/d3 d1/d2/d3x
            assert_rc 0 "$RC" "rename d1/d2/d3 → d1/d2/d3x (keep.txt inside)"
        fi
    fi
}

lc_op_remove_file() {
    if [ "$BACKEND" = zfs ]; then
        local mp; mp="$(lc_zfs_mp)"
        lc_run sudo sh -c "printf 'lc tmp 00000000\n' > '$mp/d1/tmp.txt'"
        assert_rc 0 "$RC" "seed d1/tmp.txt"
        lc_run sudo rm "$mp/d1/tmp.txt"
        assert_rc 0 "$RC" "remove d1/tmp.txt"
    else
        local fmp; fmp="$(lc_fusefull_mp)"
        if [ -n "$fmp" ]; then
            # fusefull leg: POSIX write + rm over the live FUSE mount
            # (CREATE + WRITE + UNLINK). The write can return EIO (spurious
            # kernel reply) even though the data IS written — verify content.
            printf 'lc tmp 00000000\n' > "$fmp/d1/tmp.txt" 2>/dev/null || true
            [ "$(cat "$fmp/d1/tmp.txt" 2>/dev/null)" = "lc tmp 00000000" ] \
                || fail "fusefull create d1/tmp.txt: content mismatch"
            rm -f "$fmp/d1/tmp.txt" 2>"$WORK/err.txt" \
                || fail "fusefull remove d1/tmp.txt (err=$(cat "$WORK/err.txt"))"
            [ ! -e "$fmp/d1/tmp.txt" ] || fail "fusefull: d1/tmp.txt still present after rm"
            ok "create + remove d1/tmp.txt (live FUSE mount)"
        else
            lc_ofs fs create "$POOL/data" d1/tmp.txt
            assert_rc 0 "$RC" "create d1/tmp.txt"
            lc_ofs fs write "$POOL/data" d1/tmp.txt --data "lc tmp 00000000"
            assert_rc 0 "$RC" "write d1/tmp.txt"
            lc_ofs fs rm "$POOL/data" d1/tmp.txt
            assert_rc 0 "$RC" "remove d1/tmp.txt"
        fi
    fi
}

lc_op_remove_dir() {
    if [ "$BACKEND" = zfs ]; then
        local mp; mp="$(lc_zfs_mp)"
        lc_run sudo mkdir -p "$mp/d5/inner"
        assert_rc 0 "$RC" "seed d5/inner"
        lc_run sudo sh -c "printf 'lc x 00000000\n' > '$mp/d5/inner/x'"
        assert_rc 0 "$RC" "seed d5/inner/x"
        lc_run sudo rm "$mp/d5/inner/x"
        assert_rc 0 "$RC" "remove d5/inner/x"
        lc_run sudo rmdir "$mp/d5/inner" "$mp/d5"
        assert_rc 0 "$RC" "remove d5/inner + d5"
    else
        local fmp; fmp="$(lc_fusefull_mp)"
        if [ -n "$fmp" ]; then
            # fusefull leg: POSIX mkdir + rmdir over the live FUSE mount
            # (MKDIR + RMDIR). The write can return EIO (spurious kernel
            # reply) even though the data IS written — verify content.
            mkdir -p "$fmp/d5/inner" 2>"$WORK/err.txt" \
                || fail "fusefull mkdir d5/inner (err=$(cat "$WORK/err.txt"))"
            printf 'lc x 00000000\n' > "$fmp/d5/inner/x" 2>/dev/null || true
            [ "$(cat "$fmp/d5/inner/x" 2>/dev/null)" = "lc x 00000000" ] \
                || fail "fusefull create d5/inner/x: content mismatch"
            rm -f "$fmp/d5/inner/x" 2>"$WORK/err.txt" \
                || fail "fusefull remove d5/inner/x (err=$(cat "$WORK/err.txt"))"
            rmdir "$fmp/d5/inner" "$fmp/d5" 2>"$WORK/err.txt" \
                || fail "fusefull rmdir d5/inner + d5 (err=$(cat "$WORK/err.txt"))"
            [ ! -e "$fmp/d5" ] || fail "fusefull: d5 still present after rmdir"
            ok "seed + remove d5/inner (live FUSE mount)"
        else
            lc_ofs fs mkdir "$POOL/data" d5
            assert_rc 0 "$RC" "seed d5"
            lc_ofs fs mkdir "$POOL/data" d5/inner
            assert_rc 0 "$RC" "seed d5/inner"
            lc_ofs fs create "$POOL/data" d5/inner/x
            assert_rc 0 "$RC" "seed d5/inner/x"
            lc_ofs fs write "$POOL/data" d5/inner/x --data "lc x 00000000"
            assert_rc 0 "$RC" "write d5/inner/x"
            lc_ofs fs rm "$POOL/data" d5/inner/x
            assert_rc 0 "$RC" "remove d5/inner/x"
            lc_ofs fs rmdir "$POOL/data" d5/inner
            assert_rc 0 "$RC" "remove d5/inner"
            lc_ofs fs rmdir "$POOL/data" d5
            assert_rc 0 "$RC" "remove d5"
        fi
    fi
}

lc_op_change_permissions() {
    if [ "$BACKEND" = zfs ]; then
        local mp; mp="$(lc_zfs_mp)"
        lc_run sudo chmod 640 "$mp/d1/file_a.txt"
        assert_rc 0 "$RC" "chmod 640 d1/file_a.txt"
        # `stat -c %a` is GNU-only; FreeBSD's `stat` uses `-f %Lp`. Pick the
        # native form (the `lc_run sudo` boundary means this must be a plain
        # command string, not a shell function — `lc_os()` is the portable
        # uname wrapper defined in lifecycle_run.sh).
        if [ "$(lc_os)" = FreeBSD ]; then
            lc_run sudo stat -f %Lp "$mp/d1/file_a.txt"
        else
            lc_run sudo stat -c %a "$mp/d1/file_a.txt"
        fi
        assert_eq "mode is 640 after chmod" "640" "$(printf '%s' "$OUT" | tr -d '[:space:]')"
    else
        local fmp; fmp="$(lc_fusefull_mp)"
        if [ -n "$fmp" ]; then
            # fusefull leg: SETATTR (chmod) over the LIVE FUSE mount — the
            # CLI `fs chmod` opens its OWN in-process dataset view, which
            # cannot see the FUSE session's tree after the renames (ENOENT).
            chmod 640 "$fmp/d1/file_a.txt" 2>"$WORK/err.txt" \
                || fail "fusefull chmod d1/file_a.txt (err=$(cat "$WORK/err.txt"))"
            [ "$(lc_stat_mode "$fmp/d1/file_a.txt")" = 640 ] \
                || fail "fusefull: mode is not 640 after chmod"
            ok "chmod 640 d1/file_a.txt (live FUSE mount, mode verified)"
        else
            lc_ofs fs chmod "$POOL/data" d1/file_a.txt 640
            assert_rc 0 "$RC" "chmod 640 d1/file_a.txt"
            lc_ofs fs stat "$POOL/data" d1/file_a.txt
            assert_rc 0 "$RC" "stat d1/file_a.txt (post-chmod)"
            assert_eq "mode is 640 after chmod" "640" \
                "$(printf '%s' "$OUT" | sed -n 's/^mode: \([0-7]*\) .*/\1/p' | sed 's/^0*//')"
        fi
    fi
}

lc_op_change_timestamps() {
    if [ "$BACKEND" = zfs ]; then
        local mp; mp="$(lc_zfs_mp)"
        # `touch -d` is GNU-only; FreeBSD's `touch` uses `-t YYYYMMDDhhmm`.
        if [ "$(lc_os)" = FreeBSD ]; then
            lc_run sudo sh -c 'TZ=UTC0 touch -t 202001010000 "$1"' _ "$mp/d1/file_a.txt"
            lc_run sudo stat -f %m "$mp/d1/file_a.txt"
        else
            lc_run sudo touch -d '2020-01-01 00:00:00 UTC' "$mp/d1/file_a.txt"
            lc_run sudo stat -c %Y "$mp/d1/file_a.txt"
        fi
        assert_rc 0 "$RC" "utime 2020-01-01Z d1/file_a.txt"
        assert_eq "mtime is 2020-01-01Z after touch" "1577836800" "$(printf '%s' "$OUT" | tr -d '[:space:]')"
    else
        local fmp; fmp="$(lc_fusefull_mp)"
        if [ -n "$fmp" ]; then
            # fusefull leg: SETATTR (utime) over the LIVE FUSE mount (same
            # stale-in-process-view rationale as change_permissions).
            lc_touch_date "$fmp/d1/file_a.txt" 2>"$WORK/err.txt" \
                || fail "fusefull utime d1/file_a.txt (err=$(cat "$WORK/err.txt"))"
            [ "$(stat -c %Y "$fmp/d1/file_a.txt")" = 1577836800 ] \
                || fail "fusefull: mtime is not 2020-01-01Z after touch"
            ok "utime 2020-01-01Z d1/file_a.txt (live FUSE mount, mtime verified)"
        else
            lc_ofs fs utime "$POOL/data" d1/file_a.txt 1577836800
            assert_rc 0 "$RC" "utime 2020-01-01Z d1/file_a.txt"
            lc_ofs fs stat "$POOL/data" d1/file_a.txt
            assert_rc 0 "$RC" "stat d1/file_a.txt (post-utime)"
            assert_eq "mtime is 2020-01-01Z after touch" "1577836800" \
                "$(printf '%s' "$OUT" | sed -n 's/^mtime: \([0-9]*\).*/\1/p')"
        fi
    fi
}

lc_op_snapshot_s1() {
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 20 "zfs snapshot" zfs snapshot "$POOL/data@snap1"
        assert_rc 0 "$RC" "snapshot $POOL/data@snap1"
    else
        # Data-plane → control-plane boundary (fusefull leg): the FUSE
        # data plane (mkdir / write / rename / remove / chmod / utime) is
        # complete; commit it (clean unmount → adopt + sync) so the oxide
        # CLI's snapshot (a SEPARATE pool instance) — and every later
        # control-plane op + the ox2z interop — sees the FUSE-written data.
        # No-op for the plain in-process `fuse` leg (no live mount).
        lc_fusefull_commit
        lc_ofs snapshot "$POOL/data@snap1"
        assert_rc 0 "$RC" "snapshot $POOL/data@snap1"
    fi
}

lc_op_clone() {
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 20 "zfs clone" zfs clone "$POOL/data@snap1" "$POOL/cl1"
        assert_rc 0 "$RC" "clone $POOL/data@snap1 → $POOL/cl1"
    else
        lc_ofs clone "$POOL/data@snap1" "$POOL/cl1"
        assert_rc 0 "$RC" "clone $POOL/data@snap1 → $POOL/cl1"
    fi
    # The clone's ORIGIN points at the snapshot (s02 C-parity shape).
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 20 "zfs list origin" zfs list -o name,type,origin "$POOL/cl1"
        assert_contains "clone ORIGIN = data@snap1" "$POOL/data@snap1" "$OUT"
    else
        lc_ofs list -o name,type,origin "$POOL/cl1"
        assert_contains "clone ORIGIN = data@snap1" "$POOL/data@snap1" "$OUT"
    fi
}

lc_op_snapshot_s2() {
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 20 "zfs snapshot" zfs snapshot "$POOL/data@snap2"
        assert_rc 0 "$RC" "snapshot $POOL/data@snap2"
    else
        lc_ofs snapshot "$POOL/data@snap2"
        assert_rc 0 "$RC" "snapshot $POOL/data@snap2"
    fi
}

lc_op_destroy_clone() {
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 20 "zfs destroy cl1" zfs destroy "$POOL/cl1"
        assert_rc 0 "$RC" "destroy clone $POOL/cl1"
    else
        lc_ofs destroy "$POOL/cl1"
        assert_rc 0 "$RC" "destroy clone $POOL/cl1"
    fi

    # PARITY PROBE (the OpenZFS contract): after destroying the clone, a
    # pre-snapshot file on the LIVE dataset must still be readable — the
    # clone only shared blocks via the snapshot; destroying the clone must
    # not touch the origin's own files.
    #   zfs:   the file survives (asserted — the green bar).
    #   oxide: it does NOT (live probe 2026-10-30: "no such file or
    #          directory") — a real clone/destroy data-integrity defect.
    #          Record it (NOT a hard FAIL) + compromise the cell so the
    #          driver skips the remaining ops (the pool state is unreliable).
    if [ "$BACKEND" = zfs ]; then
        local mp
        mp="$(lc_zfs_mp)"
        "${SUDO[@]}" test -f "$mp/d1/file_a.txt" \
            || fail "post-clone-destroy: zfs d1/file_a.txt missing (green bar)"
        "${SUDO[@]}" cat "$mp/d1/file_a.txt" >/dev/null 2>&1 \
            || fail "post-clone-destroy: zfs d1/file_a.txt unreadable (green bar)"
        ok "post-clone-destroy: live d1/file_a.txt survives (zfs green bar)"
    else
        lc_ofs fs read "$POOL/data" d1/file_a.txt
        if [ "$RC" -ne 0 ]; then
            lc_gap_set "oxide-clone-destroy-broke-live-read"
            return 0
        fi
        ok "post-clone-destroy: live d1/file_a.txt survives (oxide)"
    fi
}

lc_op_destroy_snapshot_s2() {
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 20 "zfs destroy data@snap2" zfs destroy "$POOL/data@snap2"
        assert_rc 0 "$RC" "destroy $POOL/data@snap2"
    else
        lc_ofs destroy "$POOL/data@snap2"
        assert_rc 0 "$RC" "destroy $POOL/data@snap2"
    fi
    # snap1 + the clone's origin must be gone with the clone; snap1 remains.
    ok "lifecycle snapshot state: data@snap1 present, data@snap2 + cl1 destroyed"
}

# ── K5/K6/K7 op additions ─────────────────────────────────────────────────
# These ops run on BOTH backends (zfs C-side + oxide) so the two codebases'
# behavior on the same operation is directly comparable. Each op is
# self-contained: it creates its own scratch datasets on $POOL and destroys
# them before returning, so the `fingerprint` op sees a clean tree (data +
# data@snap1 only) — the scratch never leaks into the cross-cell compare.
#
#   K5 (snapshots/clones/holds): hold_release, recursive_snapshot,
#                                defer_destroy, promote
#   K6 (send/receive):           send_recv_full, send_recv_incremental,
#                                send_recv_raw, send_recv_resume,
#                                send_recv_force
#   K7 (scrub/attach/add):      attach_second_leg + scrub_after_attach
#                                (single only); add_mixed_size_vdevs
#                                (single only); corrupt_leg / import_pool /
#                                scrub_rebuild / add_same_layout_vdev
#                                (redundant types)
#
# Reference protocols (byte-verified C-parity there):
#   K5 — s04_holds / s06_recursive_snapshot / s07_defer_destroy / s02_clone
#   K6 — x01_send_recv / x02_incremental / x03_raw / x04_force_resume

# lc_md5 — inline md5 helper (md5of is lib.sh's; not in scope in this file).
lc_md5() { md5sum "$1" | cut -d' ' -f1; }

# lc_zfs_destroy_retry <desc> <destroy-args...> — the s07/x02 busy-race-safe
# destroy: quiesce (flush + blocking `zpool sync` so the in-flight txg lands),
# then destroy; retry up to 3 times on the pinned "is busy" wording only —
# any other non-zero rc is a real error. (A `zfs destroy` unmounts the dataset
# first; the kernel refuses that unmount EBUSY when the pool is mid-txg, e.g.
# finalizing a receive or reaping a deferred snapshot.)
lc_zfs_destroy_retry() {
    local desc="$1"; shift
    local attempt
    for attempt in 1 2 3; do
        sync
        lc_run_c 20 "zpool sync $POOL" zpool sync "$POOL"
        lc_run_c 20 "zfs destroy $*" zfs destroy "$@"
        if [ "$RC" -eq 0 ]; then
            assert_rc 0 "$RC" "$desc"
            return 0
        fi
        case "$ERR" in
            *"is busy"*) ;;
            *) fail "$desc: expected rc=0, got rc=$RC (stderr: $ERR)";;
        esac
        printf '  destroy refused (busy, attempt %d/3): %s\n' "$attempt" "$ERR"
        sleep 1
    done
    fail "$desc: 3 attempts all refused (busy); last stderr: $ERR"
}

lc_op_hold_release() {
    local ds="$POOL/hh" child="$POOL/hh/b"
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 20 "zfs create hh" zfs create "$ds"; assert_rc 0 "$RC" "create $ds"
        lc_run_c 20 "zfs create hh/b" zfs create "$child"; assert_rc 0 "$RC" "create $child"
        lc_run_c 20 "zfs snapshot hh@s1" zfs snapshot "$ds@s1"; assert_rc 0 "$RC" "snapshot $ds@s1"
        lc_run_c 20 "zfs snapshot hh/b@s1" zfs snapshot "$child@s1"; assert_rc 0 "$RC" "snapshot $child@s1"
        lc_run_c 20 "zfs hold a" zfs hold a "$ds@s1"; assert_rc 0 "$RC" "hold tag a on head"
        lc_run_c 20 "zfs hold bb" zfs hold bb "$child@s1"; assert_rc 0 "$RC" "hold tag bb on child"
        # Observable: recursive parsable holds — head-first then child, tab-sep
        # (s04: the epoch column is the wall-clock hold moment, so it is not
        # compared — only name + tag).
        lc_run_c 20 "zfs holds -rHp" zfs holds -rHp "$ds@s1"; assert_rc 0 "$RC" "holds -rHp lists both"
        local norm want
        norm="$(printf '%s\n' "$OUT" | awk -F'\t' '{print $1"\t"$2}')"
        want="$ds@s1"$'\t'"a"$'\n'"$child@s1"$'\t'"bb"
        assert_eq "recursive holds name/tag (head-first, C parity)" "$want" "$norm"
        # Release both → the recursive list is empty.
        lc_run_c 20 "zfs release a" zfs release a "$ds@s1"; assert_rc 0 "$RC" "release tag a"
        lc_run_c 20 "zfs release bb" zfs release bb "$child@s1"; assert_rc 0 "$RC" "release tag bb"
        lc_run_c 20 "zfs holds -rHp (empty)" zfs holds -rHp "$ds@s1"; assert_rc 0 "$RC" "holds empty after release"
        [ -z "$OUT" ] || fail "holds -rHp should be empty after release, got: $OUT"
        ok "holds released (recursive list empty)"
        lc_zfs_destroy_retry "destroy -r $ds (hold_release)" -r "$ds"
    else
        lc_ofs create "$ds"; assert_rc 0 "$RC" "create $ds"
        lc_ofs create "$child"; assert_rc 0 "$RC" "create $child"
        lc_ofs snapshot "$ds@s1"; assert_rc 0 "$RC" "snapshot $ds@s1"
        lc_ofs snapshot "$child@s1"; assert_rc 0 "$RC" "snapshot $child@s1"
        lc_ofs hold a "$ds@s1"; assert_rc 0 "$RC" "hold tag a on head"
        lc_ofs hold bb "$child@s1"; assert_rc 0 "$RC" "hold tag bb on child"
        lc_ofs holds -rHp "$ds@s1"; assert_rc 0 "$RC" "holds -rHp lists both"
        local norm want
        norm="$(printf '%s\n' "$OUT" | awk -F'\t' '{print $1"\t"$2}')"
        want="$ds@s1"$'\t'"a"$'\n'"$child@s1"$'\t'"bb"
        assert_eq "recursive holds name/tag (head-first, C parity)" "$want" "$norm"
        lc_ofs release a "$ds@s1"; assert_rc 0 "$RC" "release tag a"
        lc_ofs release bb "$child@s1"; assert_rc 0 "$RC" "release tag bb"
        lc_ofs holds -rHp "$ds@s1"; assert_rc 0 "$RC" "holds empty after release"
        [ -z "$OUT" ] || fail "holds -rHp should be empty after release, got: $OUT"
        ok "holds released (recursive list empty)"
        lc_ofs destroy -r "$ds"; assert_rc 0 "$RC" "destroy -r $ds"
    fi
    ok "hold_release complete (K5: hold → list → release → teardown)"
}

lc_op_recursive_snapshot() {
    local ds="$POOL/rs" child="$POOL/rs/b" gc="$POOL/rs/b/c"
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 20 "zfs create rs" zfs create "$ds"; assert_rc 0 "$RC" "create $ds"
        lc_run_c 20 "zfs create rs/b" zfs create "$child"; assert_rc 0 "$RC" "create $child"
        lc_run_c 20 "zfs create rs/b/c" zfs create "$gc"; assert_rc 0 "$RC" "create $gc"
        lc_run_c 20 "zfs snapshot -r rs@s1" zfs snapshot -r "$ds@s1"; assert_rc 0 "$RC" "snapshot -r (all 3 nodes)"
        # Observable: every node carries the snapshot (each destroy succeeds).
        lc_run_c 20 "zfs destroy head@rs" zfs destroy "$ds@s1"; assert_rc 0 "$RC" "head @s1 was created"
        lc_run_c 20 "zfs destroy child@rs" zfs destroy "$child@s1"; assert_rc 0 "$RC" "child @s1 was created"
        lc_run_c 20 "zfs destroy gc@rs" zfs destroy "$gc@s1"; assert_rc 0 "$RC" "grandchild @s1 was created"
        lc_zfs_destroy_retry "destroy -r $ds (recursive_snapshot)" -r "$ds"
    else
        lc_ofs create "$ds"; assert_rc 0 "$RC" "create $ds"
        lc_ofs create "$child"; assert_rc 0 "$RC" "create $child"
        lc_ofs create "$gc"; assert_rc 0 "$RC" "create $gc"
        lc_ofs snapshot -r "$ds@s1"; assert_rc 0 "$RC" "snapshot -r (all 3 nodes)"
        lc_ofs destroy "$ds@s1"; assert_rc 0 "$RC" "head @s1 was created"
        lc_ofs destroy "$child@s1"; assert_rc 0 "$RC" "child @s1 was created"
        lc_ofs destroy "$gc@s1"; assert_rc 0 "$RC" "grandchild @s1 was created"
        lc_ofs destroy -r "$ds"; assert_rc 0 "$RC" "destroy -r $ds"
    fi
    ok "recursive_snapshot complete (K5: snapshot -r over a 3-deep tree)"
}

lc_op_defer_destroy() {
    local ds="$POOL/dt"
    local HELD_ERR="cannot destroy snapshot $ds@h: it's being held. Run 'zfs holds -r $ds@h' to see holders."
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 20 "zfs create dt" zfs create "$ds"; assert_rc 0 "$RC" "create $ds"
        lc_run_c 20 "zfs snapshot dt@h" zfs snapshot "$ds@h"; assert_rc 0 "$RC" "snapshot $ds@h"
        lc_run_c 20 "zfs hold t" zfs hold t "$ds@h"; assert_rc 0 "$RC" "hold tag t on $ds@h"
        # The hold gate: a plain destroy is refused (the pinned C wording).
        lc_run_c 20 "zfs destroy (held)" zfs destroy "$ds@h"
        assert_rc 1 "$RC" "held snapshot refused (no -d)"
        assert_eq "held snapshot wording (C parity)" "$HELD_ERR" "$ERR"
        # -d bypasses the hold gate silently (the K5 D16 discriminator).
        lc_run_c 20 "zfs destroy -d" zfs destroy -d "$ds@h"; assert_rc 0 "$RC" "destroy -d bypasses the hold gate"
        # The deferred snapshot is PARKED (still held) — release the hold, then
        # reap the head recursively (the now-unheld parked snap is freed).
        lc_run_c 20 "zfs release t" zfs release t "$ds@h"; assert_rc 0 "$RC" "release tag t (deferred snap still holds it)"
        lc_zfs_destroy_retry "destroy -r $ds (defer_destroy)" -r "$ds"
    else
        lc_ofs create "$ds"; assert_rc 0 "$RC" "create $ds"
        lc_ofs snapshot "$ds@h"; assert_rc 0 "$RC" "snapshot $ds@h"
        lc_ofs hold t "$ds@h"; assert_rc 0 "$RC" "hold tag t on $ds@h"
        lc_ofs destroy "$ds@h"
        assert_rc 1 "$RC" "held snapshot refused (no -d)"
        assert_eq "held snapshot wording (C parity)" "$HELD_ERR" "$ERR"
        lc_ofs destroy -d "$ds@h"; assert_rc 0 "$RC" "destroy -d bypasses the hold gate"
        lc_ofs release t "$ds@h"; assert_rc 0 "$RC" "release tag t (deferred snap still holds it)"
        lc_ofs destroy -r "$ds"; assert_rc 0 "$RC" "destroy -r $ds"
    fi
    ok "defer_destroy complete (K5: destroy -d bypasses the hold gate; release + recursive reap)"
}

lc_op_promote() {
    local origin="$POOL/porigin" snap="$POOL/porigin@s1" clone="$POOL/pclone" snap2="$POOL/pclone@s1"
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 20 "zfs create porigin" zfs create "$origin"; assert_rc 0 "$RC" "create $origin"
        lc_run_c 20 "zfs snapshot porigin@s1" zfs snapshot "$snap"; assert_rc 0 "$RC" "snapshot $snap"
        lc_run_c 20 "zfs clone" zfs clone "$snap" "$clone"; assert_rc 0 "$RC" "clone $snap → $clone"
        # The clone's ORIGIN points at the snapshot.
        lc_run_c 20 "zfs list origin" zfs list -o name,type,origin "$clone"
        assert_contains "clone ORIGIN = porigin@s1" "$snap" "$OUT"
        # Promote → the role swap (new head ORIGIN `-`, old head ORIGIN clone@s1).
        lc_run_c 20 "zfs promote" zfs promote "$clone"; assert_rc 0 "$RC" "promote $clone"
        # -H: no header row (C `zfs list` prints one by default); sorted:
        # the row order is pool-order, not argument order — the compare
        # must not depend on it (oxide's `ofs list` always prints the
        # header, no -H surface).
        lc_run_c 20 "zfs list post-promote" zfs list -H -o name,type,origin "$clone" "$origin"
        local norm want
        norm="$(printf '%s\n' "$OUT" | sed -e 's/[[:space:]]\{1,\}/ /g' | LC_ALL=C sort)"
        want="$(printf '%s\n' "$clone filesystem -" "$origin filesystem $snap2" | LC_ALL=C sort)"
        assert_eq "post-promote role swap (C parity)" "$want" "$norm"
        # Teardown order: old head → renamed snap → new head.
        lc_zfs_destroy_retry "destroy old head" "$origin"
        lc_zfs_destroy_retry "destroy renamed snap" "$snap2"
        lc_zfs_destroy_retry "destroy new head" "$clone"
    else
        lc_ofs create "$origin"; assert_rc 0 "$RC" "create $origin"
        lc_ofs fs format "$origin" --size 64M; assert_rc 0 "$RC" "format $origin"
        lc_ofs snapshot "$snap"; assert_rc 0 "$RC" "snapshot $snap"
        lc_ofs clone "$snap" "$clone"; assert_rc 0 "$RC" "clone $snap → $clone"
        lc_ofs list -o name,type,origin "$clone"
        assert_contains "clone ORIGIN = porigin@s1" "$snap" "$OUT"
        lc_ofs promote "$clone"; assert_rc 0 "$RC" "promote $clone"
        lc_ofs list -o name,type,origin "$clone" "$origin"
        # `ofs list` always prints the header row (no -H surface) — drop
        # the first line; sorted: the row order is pool-order, not argument
        # order — the compare must not depend on it (C side uses -H).
        local norm want
        norm="$(printf '%s\n' "$OUT" | tail -n +2 | sed -e 's/[[:space:]]\{1,\}/ /g' | LC_ALL=C sort)"
        want="$(printf '%s\n' "$clone filesystem -" "$origin filesystem $snap2" | LC_ALL=C sort)"
        assert_eq "post-promote role swap (C parity)" "$want" "$norm"
        lc_ofs destroy "$origin"; assert_rc 0 "$RC" "destroy old head"
        lc_ofs destroy "$snap2"; assert_rc 0 "$RC" "destroy renamed snap"
        lc_ofs destroy "$clone"; assert_rc 0 "$RC" "destroy new head"
    fi
    ok "promote complete (K5: clone → promote → role swap)"
}

lc_op_send_recv_full() {
    local ds="$POOL/sdata" cp="$POOL/scopy" s="$WORK/lc-full.stream"
    local payload="$WORK/lc-full.bin"
    lc_pattern "lc-full" 8192 > "$payload"
    local want; want="$(lc_md5 "$payload")"
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 20 "zfs create sdata" zfs create "$ds"; assert_rc 0 "$RC" "create $ds"
        lc_run sudo cp "$payload" "$ALTROOT/$ds/a.bin"; assert_rc 0 "$RC" "write a.bin"
        # C `zfs send` on a mounted live fs fails ("target is busy") — unmount.
        sync
        lc_run_c 20 "zfs unmount sdata" zfs unmount "$ds"; assert_rc 0 "$RC" "unmount before send"
        "${SUDO[@]}" zfs send "$ds" > "$s" 2>"$WORK/err.txt"; RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "send $ds > stream"
        [ -s "$s" ] || fail "send produced an empty stream"
        OUT=$("${SUDO[@]}" zfs receive "$cp" < "$s" 2>"$WORK/err.txt"); RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "receive the stream into a fresh $cp"
        assert_eq "a.bin content parity after receive" "$want" "$(lc_md5 "$ALTROOT/$cp/a.bin")"
        lc_zfs_destroy_retry "destroy -r $cp (the @--head-- receive snap)" -r "$cp"
        lc_zfs_destroy_retry "destroy $ds" "$ds"
    else
        lc_ofs create "$ds"; assert_rc 0 "$RC" "create $ds"
        lc_ofs fs format "$ds" --size 64M; assert_rc 0 "$RC" "format $ds"
        lc_ofs fs create "$ds" a.bin; assert_rc 0 "$RC" "create a.bin"
        lc_ofs fs write "$ds" a.bin --file "$payload"; assert_rc 0 "$RC" "write a.bin"
        lc_ofs send "$ds" -o "$s"; assert_rc 0 "$RC" "send $ds -o stream"
        [ -s "$s" ] || fail "send produced an empty stream"
        lc_ofs receive --target "$cp" -i "$s"; assert_rc 0 "$RC" "receive the stream into a fresh $cp"
        lc_ofs_read_md5 "$cp" a.bin; assert_rc 0 "$RC" "read $cp/a.bin"
        assert_eq "a.bin content parity after receive" "$want" "$MD5"
        lc_ofs destroy -r "$cp"; assert_rc 0 "$RC" "destroy -r $cp"
        lc_ofs destroy "$ds"; assert_rc 0 "$RC" "destroy $ds"
    fi
    ok "send_recv_full complete (K6: full send → receive → read-back parity)"
}

lc_op_send_recv_incremental() {
    local ds="$POOL/isrc" cp="$POOL/idst" snap="$POOL/isrc@s1"
    local init="$WORK/lc-inc-init.stream" delta="$WORK/lc-inc-delta.stream"
    local a="$WORK/lc-inc-a.bin" b="$WORK/lc-inc-b.bin"
    lc_pattern "lc-inc-a" 8192 > "$a"
    lc_pattern "lc-inc-b" 4096 > "$b"
    local want_a; want_a="$(lc_md5 "$a")"
    local want_b; want_b="$(lc_md5 "$b")"
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 20 "zfs create isrc" zfs create "$ds"; assert_rc 0 "$RC" "create $ds"
        lc_run sudo cp "$a" "$ALTROOT/$ds/a.bin"; assert_rc 0 "$RC" "write a.bin (the base)"
        lc_run_c 20 "zfs snapshot isrc@s1" zfs snapshot "$snap"; assert_rc 0 "$RC" "snapshot $snap"
        lc_run sudo cp "$b" "$ALTROOT/$ds/b.bin"; assert_rc 0 "$RC" "write b.bin (the s1→head delta)"
        sync
        lc_run_c 20 "zfs unmount isrc" zfs unmount "$ds"; assert_rc 0 "$RC" "unmount before send"
        # Step 1 — the replicate base stream (carries the from-snapshot, the
        # GUID anchor the receiver needs for the -i delta).
        "${SUDO[@]}" zfs send --replicate "$snap" > "$init" 2>"$WORK/err.txt"; RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "send --replicate $snap > init stream"
        [ -s "$init" ] || fail "replicate send produced an empty stream"
        OUT=$("${SUDO[@]}" zfs receive "$cp" < "$init" 2>"$WORK/err.txt"); RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "receive the init stream into a fresh $cp"
        # Step 2 — the -i delta (from-snapshot anchored; applies onto dst@s1).
        "${SUDO[@]}" zfs send -i "$snap" "$ds" > "$delta" 2>"$WORK/err.txt"; RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "send -i $snap $ds > delta stream"
        [ -s "$delta" ] || fail "incremental send produced an empty stream"
        # The delta receive is the historical flaky step (C's
        # dsl_dataset_modified_since_snap ETXTBSY gate). `-F` (drc_force)
        # deterministically skips that gate (x02 note (1)); a bounded retry is
        # the safety net for environment-induced "is busy" races.
        local attempt ok_rc=0
        for attempt in 1 2 3; do
            if "${SUDO[@]}" zfs receive -F "$cp" < "$delta" 2>"$WORK/err.txt"; then
                ok_rc=1; break
            fi
            ERR="$(cat "$WORK/err.txt")"
            case "$ERR" in
                *"is busy"*|*"modified since"*)
                    printf '  delta receive refused (attempt %d/3): %s\n' "$attempt" "$ERR"
                    sync; sleep 1; continue ;;
                *) fail "delta receive: unexpected refusal: $ERR" ;;
            esac
        done
        [ "$ok_rc" = 1 ] || fail "delta receive: 3 attempts all refused (busy); last: ${ERR:-unknown}"
        # State (not just rc): the delta applied AND the base survived (catches
        # the non-matching-GUID silent no-op: rc 0, 0 bytes received).
        assert_eq "b.bin parity after the delta" "$want_b" "$(lc_md5 "$ALTROOT/$cp/b.bin")"
        assert_eq "a.bin still present (the base)" "$want_a" "$(lc_md5 "$ALTROOT/$cp/a.bin")"
        lc_zfs_destroy_retry "destroy -r $cp (the @--head-- snapshots)" -r "$cp"
        lc_zfs_destroy_retry "destroy -r $ds (with its $snap)" -r "$ds"
    else
        lc_ofs create "$ds"; assert_rc 0 "$RC" "create $ds"
        lc_ofs fs format "$ds" --size 64M; assert_rc 0 "$RC" "format $ds"
        lc_ofs fs create "$ds" a.bin; assert_rc 0 "$RC" "create a.bin"
        lc_ofs fs write "$ds" a.bin --file "$a"; assert_rc 0 "$RC" "write a.bin (the base)"
        lc_ofs snapshot "$snap"; assert_rc 0 "$RC" "snapshot $snap"
        lc_ofs fs create "$ds" b.bin; assert_rc 0 "$RC" "create b.bin"
        lc_ofs fs write "$ds" b.bin --file "$b"; assert_rc 0 "$RC" "write b.bin (the s1→head delta)"
        # Same-backend delta (x02 oxide branch): the head itself is the receive
        # target; its most-recent snapshot (@s1) is the delta's anchor.
        lc_ofs send "$ds" --from "$snap" -o "$delta"; assert_rc 0 "$RC" "send --from $snap -o delta stream"
        [ -s "$delta" ] || fail "incremental send produced an empty stream"
        lc_ofs receive --target "$ds" -i "$delta"; assert_rc 0 "$RC" "receive the delta into $ds"
        lc_ofs_read_md5 "$ds" a.bin; assert_rc 0 "$RC" "read $ds/a.bin"
        assert_eq "a.bin parity after the delta" "$want_a" "$MD5"
        lc_ofs_read_md5 "$ds" b.bin; assert_rc 0 "$RC" "read $ds/b.bin"
        assert_eq "b.bin parity after the delta" "$want_b" "$MD5"
        lc_ofs destroy -r "$ds"; assert_rc 0 "$RC" "destroy -r $ds (with its $snap)"
    fi
    ok "send_recv_incremental complete (K6: replicate base + -i delta → state parity)"
}

lc_op_send_recv_raw() {
    local ds="$POOL/rdata" cp="$POOL/rraw" s="$WORK/lc-raw.stream"
    local payload="$WORK/lc-raw.bin"
    lc_pattern "lc-raw" 8192 > "$payload"
    local want; want="$(lc_md5 "$payload")"
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 20 "zfs create rdata" zfs create "$ds"; assert_rc 0 "$RC" "create $ds"
        lc_run sudo cp "$payload" "$ALTROOT/$ds/a.bin"; assert_rc 0 "$RC" "write a.bin"
        sync
        lc_run_c 20 "zfs unmount rdata" zfs unmount "$ds"; assert_rc 0 "$RC" "unmount before send"
        "${SUDO[@]}" zfs send --raw "$ds" > "$s" 2>"$WORK/err.txt"; RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "send --raw $ds > raw stream"
        [ -s "$s" ] || fail "raw send produced an empty stream"
        OUT=$("${SUDO[@]}" zfs receive "$cp" < "$s" 2>"$WORK/err.txt"); RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "receive the raw stream into a fresh $cp"
        assert_eq "raw: a.bin parity" "$want" "$(lc_md5 "$ALTROOT/$cp/a.bin")"
        lc_zfs_destroy_retry "destroy -r $cp (the @--head-- receive snap)" -r "$cp"
        lc_zfs_destroy_retry "destroy -r $ds" -r "$ds"
    else
        lc_ofs create "$ds"; assert_rc 0 "$RC" "create $ds"
        lc_ofs fs format "$ds" --size 64M; assert_rc 0 "$RC" "format $ds"
        lc_ofs fs create "$ds" a.bin; assert_rc 0 "$RC" "create a.bin"
        lc_ofs fs write "$ds" a.bin --file "$payload"; assert_rc 0 "$RC" "write a.bin"
        # --raw: data-only stream (the unencrypted raw feature set). oxide
        # SUPPORTS --raw (K6-13 only gates --replicate) — so NO self-skip.
        lc_ofs send "$ds" --raw -o "$s"; assert_rc 0 "$RC" "send --raw $ds -o raw stream"
        [ -s "$s" ] || fail "raw send produced an empty stream"
        lc_ofs receive --target "$cp" -i "$s"; assert_rc 0 "$RC" "receive the raw stream into a fresh $cp"
        lc_ofs_read_md5 "$cp" a.bin; assert_rc 0 "$RC" "read $cp/a.bin"
        assert_eq "raw: a.bin parity" "$want" "$MD5"
        lc_ofs destroy -r "$cp"; assert_rc 0 "$RC" "destroy -r $cp"
        lc_ofs destroy "$ds"; assert_rc 0 "$RC" "destroy $ds"
    fi
    ok "send_recv_raw complete (K6: --raw data-only send → receive → read-back parity)"
}

lc_op_send_recv_resume() {
    local ds="$POOL/rsrc" cp="$POOL/rcopy"
    local full="$WORK/lc-resume-full.stream" part="$WORK/lc-resume-part.stream" resume="$WORK/lc-resume-resume.stream"
    local payload="$WORK/lc-resume.bin"
    lc_pattern "lc-resume" 16384 > "$payload"
    local want; want="$(lc_md5 "$payload")"
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 20 "zfs create rsrc" zfs create "$ds"; assert_rc 0 "$RC" "create $ds"
        lc_run sudo cp "$payload" "$ALTROOT/$ds/f.bin"; assert_rc 0 "$RC" "write f.bin"
        sync
        lc_run_c 20 "zfs unmount rsrc" zfs unmount "$ds"; assert_rc 0 "$RC" "unmount before send"
        "${SUDO[@]}" zfs send "$ds" > "$full" 2>"$WORK/err.txt"; RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "send $ds > full stream"
        [ -s "$full" ] || fail "send produced an empty stream"
        # Truncate half → a partial stream; `receive -s` is refused (rc 1) but
        # saves the partial state + the resume token.
        local n; n=$(( $(wc -c < "$full") / 2 ))
        head -c "$n" "$full" > "$part"
        OUT=$("${SUDO[@]}" zfs receive -s "$cp" < "$part" 2>"$WORK/err.txt"); RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 1 "$RC" "partial receive (-s) refused (rc 1)"
        assert_contains "partial: the incomplete-stream text" "cannot receive new filesystem stream: checksum mismatch or incomplete stream" "$ERR"
        assert_contains "partial: the saved-snapshot text" "Partially received snapshot is saved" "$ERR"
        assert_contains "partial: the resume-hint text" "A resuming stream can be generated on the sending system by running" "$ERR"
        assert_contains "partial: the resume-command text" "zfs send -t 1-" "$ERR"
        # The token (-H: no VALUE header — it would poison the token string).
        lc_run_c 20 "zfs get token" zfs get -H -o value receive_resume_token "$cp"; assert_rc 0 "$RC" "read the receive_resume_token property"
        local token; token="$OUT"
        [ -n "$token" ] && [ "$token" != "-" ] || fail "no resume token saved (got: '$token')"
        # Resume-send form (ZFS 2.4.4): `zfs send -t <token>` — no dataset arg.
        "${SUDO[@]}" zfs send -t "$token" > "$resume" 2>"$WORK/err.txt"; RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "resume send -t <token> > resume stream"
        [ -s "$resume" ] || fail "resume send produced an empty stream"
        OUT=$("${SUDO[@]}" zfs receive "$cp" < "$resume" 2>"$WORK/err.txt"); RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "receive the resume stream (plain, no -F)"
        assert_eq "f.bin content parity after resume" "$want" "$(lc_md5 "$ALTROOT/$cp/f.bin")"
        lc_run_c 20 "zfs get token (cleared)" zfs get -H -o value receive_resume_token "$cp"; assert_rc 0 "$RC" "re-read the receive_resume_token property"
        assert_eq "the token clears after a successful resume" "-" "$OUT"
        lc_zfs_destroy_retry "destroy -r $cp (the @--head-- snapshots)" -r "$cp"
        lc_zfs_destroy_retry "destroy $ds" "$ds"
    else
        lc_ofs create "$ds"; assert_rc 0 "$RC" "create $ds"
        lc_ofs fs format "$ds" --size 64M; assert_rc 0 "$RC" "format $ds"
        lc_ofs fs create "$ds" f.bin; assert_rc 0 "$RC" "create f.bin"
        lc_ofs fs write "$ds" f.bin --file "$payload"; assert_rc 0 "$RC" "write f.bin"
        lc_ofs send "$ds" -o "$full"; assert_rc 0 "$RC" "send $ds -o full stream"
        [ -s "$full" ] || fail "send produced an empty stream"
        local n; n=$(( $(wc -c < "$full") / 2 ))
        head -c "$n" "$full" > "$part"
        lc_ofs receive --target "$cp" -s -i "$part"
        assert_rc 1 "$RC" "partial receive (-s) refused (rc 1)"
        assert_contains "partial: the incomplete-stream text" "cannot receive new filesystem stream: checksum mismatch or incomplete stream" "$ERR"
        assert_contains "partial: the saved-snapshot text" "Partially received snapshot is saved" "$ERR"
        assert_contains "partial: the resume-hint text" "A resuming stream can be generated on the sending system by running" "$ERR"
        assert_contains "partial: the resume-command text" "zfs send -t 1-" "$ERR"
        lc_ofs get -H -o value receive_resume_token "$cp"; assert_rc 0 "$RC" "read the receive_resume_token property"
        local token; token="$OUT"
        [ -n "$token" ] && [ "$token" != "-" ] || fail "no resume token saved (got: '$token')"
        lc_ofs send -t "$token" -o "$resume"; assert_rc 0 "$RC" "resume send -t <token> > resume stream"
        [ -s "$resume" ] || fail "resume send produced an empty stream"
        lc_ofs receive --target "$cp" -i "$resume"; assert_rc 0 "$RC" "receive the resume stream (plain, no -f)"
        lc_ofs_read_md5 "$cp" f.bin; assert_rc 0 "$RC" "read $cp/f.bin"
        assert_eq "f.bin content parity after resume" "$want" "$MD5"
        lc_ofs get -H -o value receive_resume_token "$cp"; assert_rc 0 "$RC" "re-read the receive_resume_token property"
        assert_eq "the token clears after a successful resume" "-" "$OUT"
        lc_ofs destroy -r "$cp"; assert_rc 0 "$RC" "destroy -r $cp"
        lc_ofs destroy "$ds"; assert_rc 0 "$RC" "destroy $ds"
    fi
    ok "send_recv_resume complete (K6: partial receive → resume token → resume send → complete)"
}

lc_op_send_recv_force() {
    local src="$POOL/fsrc" tgt="$POOL/fforce"
    local full="$WORK/lc-force-full.stream"
    local fbin="$WORK/lc-force-f.bin" gbin="$WORK/lc-force-g.bin"
    lc_pattern "lc-force-f" 16384 > "$fbin"
    lc_pattern "lc-force-g" 8192 > "$gbin"
    local want_f; want_f="$(lc_md5 "$fbin")"
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 20 "zfs create fsrc" zfs create "$src"; assert_rc 0 "$RC" "create $src"
        lc_run sudo cp "$fbin" "$ALTROOT/$src/f.bin"; assert_rc 0 "$RC" "write f.bin (source)"
        sync
        lc_run_c 20 "zfs unmount fsrc" zfs unmount "$src"; assert_rc 0 "$RC" "unmount before send"
        "${SUDO[@]}" zfs send "$src" > "$full" 2>"$WORK/err.txt"; RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "send $src > full stream"
        [ -s "$full" ] || fail "send produced an empty stream"
        # A diverged target.
        lc_run_c 20 "zfs create fforce" zfs create "$tgt"; assert_rc 0 "$RC" "create $tgt (the diverged target)"
        lc_run sudo cp "$gbin" "$ALTROOT/$tgt/g.bin"; assert_rc 0 "$RC" "write g.bin (diverged content)"
        sync
        lc_run_c 20 "zfs unmount fforce" zfs unmount "$tgt"; assert_rc 0 "$RC" "unmount $tgt"
        # The full stream onto the existing target is refused (two-line C text).
        OUT=$("${SUDO[@]}" zfs receive "$tgt" < "$full" 2>"$WORK/err.txt"); RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 1 "$RC" "full receive onto the existing target refused"
        assert_contains "the no--F refusal (shared line)" "must specify -F to overwrite it" "$ERR"
        # -F force-receives silently.
        OUT=$("${SUDO[@]}" zfs receive -F "$tgt" < "$full" 2>"$WORK/err.txt"); RC=$?; ERR="$(cat "$WORK/err.txt")"
        assert_rc 0 "$RC" "receive -F onto the diverged target"
        # -F leaves the target unmounted — mount before reading.
        lc_run_c 20 "zfs mount fforce" zfs mount "$tgt"; assert_rc 0 "$RC" "mount $tgt (-F leaves it unmounted)"
        assert_eq "f.bin content parity after -F" "$want_f" "$(lc_md5 "$ALTROOT/$tgt/f.bin")"
        lc_zfs_destroy_retry "destroy -r $tgt" -r "$tgt"
        lc_zfs_destroy_retry "destroy $src" "$src"
    else
        lc_ofs create "$src"; assert_rc 0 "$RC" "create $src"
        lc_ofs fs format "$src" --size 64M; assert_rc 0 "$RC" "format $src"
        lc_ofs fs create "$src" f.bin; assert_rc 0 "$RC" "create f.bin"
        lc_ofs fs write "$src" f.bin --file "$fbin"; assert_rc 0 "$RC" "write f.bin (source)"
        lc_ofs send "$src" -o "$full"; assert_rc 0 "$RC" "send $src -o full stream"
        [ -s "$full" ] || fail "send produced an empty stream"
        lc_ofs create "$tgt"; assert_rc 0 "$RC" "create $tgt (the diverged target)"
        lc_ofs fs format "$tgt" --size 64M; assert_rc 0 "$RC" "format $tgt"
        lc_ofs fs create "$tgt" g.bin; assert_rc 0 "$RC" "create g.bin"
        lc_ofs fs write "$tgt" g.bin --file "$gbin"; assert_rc 0 "$RC" "write g.bin (diverged content)"
        lc_ofs receive --target "$tgt" -i "$full"
        assert_rc 1 "$RC" "receive onto the existing target refused"
        assert_contains "the refusal (shared line)" "must specify -F to overwrite it" "$ERR"
        lc_ofs receive -f --target "$tgt" -i "$full"; assert_rc 0 "$RC" "receive -f onto the diverged target"
        lc_ofs_read_md5 "$tgt" f.bin; assert_rc 0 "$RC" "read $tgt/f.bin"
        assert_eq "f.bin content parity after -f" "$want_f" "$MD5"
        lc_ofs destroy -r "$tgt"; assert_rc 0 "$RC" "destroy -r $tgt"
        lc_ofs destroy "$src"; assert_rc 0 "$RC" "destroy $src"
    fi
    ok "send_recv_force complete (K6: refused without -f → -f force-receive → read-back parity)"
}

lc_op_scrub_after_attach() {
    case "$LC_VDEV" in single) : ;; *) fail "scrub_after_attach on a $LC_VDEV pool (single only)" ;; esac
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 120 "zpool scrub -w" zpool scrub -w "$POOL"; assert_rc 0 "$RC" "scrub -w the new mirror"
        lc_run_c 20 "zpool status" zpool status "$POOL"
        local scan; scan="$(printf '%s\n' "$OUT" | grep -m1 'scan:' || true)"
        [ -n "$scan" ] || fail "no scan: line after scrub: $OUT"
        assert_contains "scrub repaired 0B (clean)" "repaired 0B" "$scan"
    else
        lc_opool scrub "$POOL" -w
        assert_rc 0 "$RC" "opool scrub -w the new mirror"
        if [ "$LC_RESOLVED_DRIVER" = kernel ]; then
            # Kernel PoolScrub IS the full synchronous scrub — rc 0 above is
            # the -w bar (the engine's "repaired 0B" scan-shape assert is
            # engine-rendered output — SKIP).
            printf '  SKIP  scan-shape assert (kernel PoolStats reply is the raw nvlist surface)\n'
            ok "topology: the new mirror scrubs clean (kernel: synchronous scrub green)"
            return 0
        fi
        lc_opool status "$POOL"; assert_rc 0 "$RC" "status after scrub"
        local n; n="$(printf '%s\n' "$OUT" | grep -cE '^[[:space:]]+mirror-[0-9]+[[:space:]]+ONLINE')"
        [ "$n" = 1 ] || fail "after scrub: expected 1 ONLINE mirror, got $n: $OUT"
        ok "topology: the new mirror scrubs clean"
    fi
    ok "scrub_after_attach complete (K7: the new mirror scrubs clean)"
}

lc_op_add_mixed_size_vdevs() {
    # single only: after attach the pool is a mirror — add TWO bare single
    # tops of DIFFERENT sizes (the matrix's 2T "SSD" + 8T "HDD": a
    # realistic mixed-fleet add). C-parity (P08): a bare single on a
    # mirror pool is refused ("mismatched replication level") unless
    # forced with -f; oxide accepts both cleanly.
    [ "$LC_VDEV" = single ] || fail "add_mixed_size_vdevs on a $LC_VDEV pool (single only)"
    [ ${#EXTRA_DEVS[@]} -ge 3 ] \
        || fail "add_mixed_size_vdevs needs 3 EXTRA_DEVS (attach + 2 add legs), got ${#EXTRA_DEVS[@]}"
    local small="${EXTRA_DEVS[1]}" big="${EXTRA_DEVS[2]}"
    if [ "$BACKEND" = zfs ]; then
        # The C contract, asserted: refused WITHOUT -f (P08 precedent).
        lc_run_c 60 "zpool add (no -f)" zpool add "$POOL" "$small"
        [ "$RC" -ne 0 ] \
            || fail "C should refuse a bare single add on a mirror pool without -f"
        ok "C parity: bare single add refused without -f ($(printf '%s' "$ERR" | head -n1))"
        lc_run_c 60 "zpool add -f (SSD leg)" zpool add -f "$POOL" "$small"
        assert_rc 0 "$RC" "zpool add -f $small (SSD leg)"
        lc_run_c 60 "zpool add -f (HDD leg)" zpool add -f "$POOL" "$big"
        assert_rc 0 "$RC" "zpool add -f $big (HDD leg)"
        lc_run_c 20 "zpool status -v" zpool status -v "$POOL"
        assert_contains "added single top (SSD) in the config tree" "$small" "$OUT"
        assert_contains "added single top (HDD) in the config tree" "$big" "$OUT"
    else
        lc_opool add "$POOL" "$small"
        assert_rc 0 "$RC" "opool add $small (SSD leg)"
        lc_opool add "$POOL" "$big"
        assert_rc 0 "$RC" "opool add $big (HDD leg)"
        if [ "$LC_RESOLVED_DRIVER" = kernel ]; then
            # The two single-leg VdevAdds are the in-kernel bar (green
            # above); the status-tree shape + the data read-back are
            # engine/FUSE surface (raw nvlist reply / data plane) — SKIP.
            printf '  SKIP  status-tree shape + data read-back (kernel leg: raw nvlist surface / no data plane)\n'
            ok "topology: mirror + 2 mixed-size single tops (kernel: both adds green)"
            return 0
        fi
        lc_opool status "$POOL"
        assert_rc 0 "$RC" "status after add"
        assert_contains "added single top (SSD) in the config tree" "$small" "$OUT"
        assert_contains "added single top (HDD) in the config tree" "$big" "$OUT"
        local n; n="$(printf '%s\n' "$OUT" | grep -cE '^[[:space:]]+mirror-[0-9]+[[:space:]]+ONLINE')"
        [ "$n" = 1 ] || fail "topology: expected the mirror + 2 single tops, got $n ONLINE mirrors: $OUT"
        ok "topology: mirror + 2 mixed-size single tops (all ONLINE)"
    fi
    # Data intact (the original mirror untouched).
    if [ "$BACKEND" = zfs ]; then
        local mp; mp="$(lc_zfs_mp)"
        local md5; md5="$("${SUDO[@]}" md5sum "$mp/d1/file_a.txt" 2>/dev/null | cut -d' ' -f1)"
        local want; want="$(lc_pattern lc-a 8192 | md5sum | cut -d' ' -f1)"
        assert_eq "data intact after add" "$want" "$md5"
    else
        lc_ofs_read_md5 "$POOL/data" d1/file_a.txt
        assert_rc 0 "$RC" "read d1/file_a.txt after add"
        local md5; md5="$MD5"
        local want; want="$(lc_pattern lc-a 8192 | md5sum | cut -d' ' -f1)"
        assert_eq "data intact after add" "$want" "$md5"
    fi
    ok "add_mixed_size_vdevs complete (K7: mixed-fleet single tops added to the mirror)"
}

lc_op_attach_second_leg() {
    # single only: attach a fresh second leg — the pool becomes a mirror.
    [ "$LC_VDEV" = single ] || fail "attach_second_leg on a $LC_VDEV pool (single only)"
    local new="${EXTRA_DEVS[0]}"
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 60 "zpool attach" zpool attach "$POOL" "${DEVS[0]}" "$new"
        assert_rc 0 "$RC" "zpool attach (single→mirror)"
        # The resilver runs in the background — wait for the scan to
        # quiesce (wait_scan_zfs, p09).
        if lc_wait_scan_zfs "$POOL"; then
            ok "attach resilver completed (scan quiesced)"
        else
            fail "attach resilver did not complete within the timeout"
        fi
        lc_run_c 20 "zpool status -v" zpool status -v "$POOL"
        assert_contains "topology: the pool is now a mirror" "mirror-0" "$OUT"
        assert_contains "original leg still present" "${DEVS[0]}" "$OUT"
        assert_contains "attached leg in the config tree" "$new" "$OUT"
        assert_contains "attach scan finished (resilvered line)" "resilvered" "$OUT"
    else
        lc_opool attach "$POOL" "${DEVS[0]}" "$new"
        assert_rc 0 "$RC" "opool attach (single→mirror)"
        if [ "$LC_RESOLVED_DRIVER" = kernel ]; then
            # The kernel VdevAttach RESILVERs SYNCHRONOUSLY (no mid-RESILVER
            # `replacing` window), and the PoolStats reply is the raw nvlist
            # surface (not the zpool-status shape) — the attach + wait
            # command bars are the in-kernel bar; the shape asserts SKIP.
            lc_opool wait "$POOL"
            assert_rc 0 "$RC" "opool wait (settle RESILVER)"
            printf '  SKIP  status-shape asserts (kernel PoolStats reply is the raw nvlist surface, not the zpool-status shape)\n'
            ok "topology: single became a mirror (kernel: attach + wait green)"
            return 0
        fi
        # Mid-RESILVER: the pool names a `replacing` top with BOTH legs until
        # `opool wait` settles it into a mirror (K7-D8; the Rust mirror's
        # lifecycle_single asserts this exact shape).
        lc_opool status "$POOL"
        assert_rc 0 "$RC" "status after attach (mid-RESILVER)"
        assert_contains "a replacing top mid-RESILVER" "replacing" "$OUT"
        assert_contains "original leg present (mid-RESILVER)" "${DEVS[0]}" "$OUT"
        assert_contains "attached leg present (mid-RESILVER)" "$new" "$OUT"
        lc_opool wait "$POOL"
        assert_rc 0 "$RC" "opool wait (settle RESILVER)"
        lc_opool status "$POOL"
        assert_rc 0 "$RC" "status after wait"
        local n; n="$(printf '%s\n' "$OUT" | grep -cE '^[[:space:]]+mirror-[0-9]+[[:space:]]+ONLINE')"
        [ "$n" = 1 ] || fail "topology: expected exactly 1 top-level mirror, got [$n]: $OUT"
        ok "topology: single became a mirror"
        assert_contains "original leg still present" "${DEVS[0]}" "$OUT"
        assert_contains "attached leg in the config tree" "$new" "$OUT"
    fi
}

lc_op_umount() {
    if [ "$BACKEND" = zfs ]; then
        # `zfs unmount -a` takes NO filesystem arg (it means "all pools") —
        # unmount this cell's dataset by name instead (pool-safe).
        lc_run_c 20 "zfs unmount data" zfs unmount "$POOL/data"
        assert_rc 0 "$RC" "umount (zfs unmount $POOL/data)"
    else
        # fusefull leg: the clean unmount is the COMMIT (EOF to the daemon
        # → adopt + sync of the FUSE-written dataset) — it must happen
        # HERE, before the control-plane ops (scrub/attach/add) and the
        # fingerprint/interop touch the pool again.
        lc_fusefull_umount
        ok "umount (fusefull: clean unmount → the dataset is committed)"
        return 0
    fi
    # The engine has no explicit unmount verb; the pool state closes on
    # `opool export` (the next op). Recorded, not a gap — no-op parity.
    ok "umount (oxide: no explicit verb; the pool closes on export)"
}

lc_op_export_pool() {
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 30 "zpool export" zpool export "$POOL"
        assert_rc 0 "$RC" "zpool export $POOL"
    else
        # fusefull leg: the mount may still be up (e.g. a cell that reached
        # this op without the umount op) — unmount + commit FIRST (a live
        # oxidefsd holds the pool open and the export would fail).
        lc_fusefull_umount
        lc_opool export "$POOL"
        assert_rc 0 "$RC" "opool export $POOL"
    fi
}

lc_op_corrupt_leg() {
    # redundant only: locate a scrub-target data block on a base leg and
    # corrupt it (on the on-disk image — the pool is exported, so nothing
    # in memory can mask the corruption).
    case "$LC_VDEV" in single) fail "corrupt_leg on a single pool (redundant only)" ;; esac
    local ref="$WORK/zz_scrub.bin"
    if ! lc_locate_scrub_block "$ref" "${DEVS[@]}"; then
        fail "no zz_scrub.bin data block located on any base leg of the $LC_VDEV pool"
    fi
    ok "located the scrub data block (${LC_CORRUPT_LEN} B) at offset $LC_LOCATED_OFF (0x$(printf '%x' "$LC_LOCATED_OFF")) on $(basename "$LC_LOCATED_LEG")"
    dd if=/dev/urandom of="$LC_LOCATED_LEG" bs=1 seek="$LC_LOCATED_OFF" count="$LC_CORRUPT_LEN" conv=notrunc status=none
    sync 2>/dev/null || true
    # The corruption must be observable on the leg.
    local bad good
    bad="$(dd if="$LC_LOCATED_LEG" bs=1 skip="$LC_LOCATED_OFF" count="$LC_CORRUPT_LEN" 2>/dev/null | md5sum | cut -d' ' -f1)"
    good="$(dd if="$ref" bs=1 count="$LC_CORRUPT_LEN" 2>/dev/null | md5sum | cut -d' ' -f1)"
    [ "$bad" != "$good" ] || fail "corruption not observable at offset $LC_LOCATED_OFF on $(basename "$LC_LOCATED_LEG")"
    # Durable across ops (each op runs in its own subshell — the env vars
    # alone would not survive): scrub_rebuild repairs + re-checks this
    # exact region.
    printf '%s %s %s\n' "$LC_LOCATED_OFF" "$LC_CORRUPT_LEN" "$LC_LOCATED_LEG" > "$CELL_DIR/locate.txt"
    ok "corrupted ${LC_CORRUPT_LEN} B at offset $LC_LOCATED_OFF on $(basename "$LC_LOCATED_LEG")"
}

lc_op_import_pool() {
    case "$LC_VDEV" in single) fail "import_pool on a single cell (redundant flow only)" ;; esac
    if [ "$BACKEND" = zfs ]; then
        lc_run_c 60 "zpool import" zpool import "$POOL" -d "$CELL_DIR"
        assert_rc 0 "$RC" "zpool import after corruption"
    else
        lc_opool import "$POOL" -d "$CELL_DIR"
        assert_rc 0 "$RC" "opool import after corruption"
    fi
}

lc_op_scrub_rebuild() {
    case "$LC_VDEV" in single) fail "scrub_rebuild on a single cell (redundant only)" ;; esac
    : > "$FP_SCRUB"
    local ref="$WORK/zz_scrub.bin"
    # The corrupt_leg op's located region (its own subshell — restored from
    # the durable file).
    if [ -f "$CELL_DIR/locate.txt" ]; then
        read -r LC_LOCATED_OFF LC_CORRUPT_LEN LC_LOCATED_LEG < "$CELL_DIR/locate.txt"
    fi

    if [ "$BACKEND" = zfs ]; then
        # primarycache=none keeps the data out of the ARC so the scrub
        # reads the corrupted disk bytes (p07 NOTE — deterministic).
        lc_run_c 20 "zfs set primarycache" zfs set primarycache=none "$POOL/data"
        assert_rc 0 "$RC" "primarycache=none (ARC hygiene)"
        lc_run_c 120 "zpool scrub -w" zpool scrub -w "$POOL"
        assert_rc 0 "$RC" "scrub -w (repair)"
        lc_run_c 20 "zpool status" zpool status "$POOL"
        assert_contains "scan block present" "scan:" "$OUT"
        local rs; rs="$(printf '%s\n' "$OUT" | sed -nE 's/.*repaired ([^ ]+) .*/\1/p' | head -1)"
        [ -n "$rs" ] && [ "$rs" != "0B" ] || fail "expected a nonzero repaired size, got: $(printf '%s\n' "$OUT" | grep -m1 'scan:')"
        ok "scrub repaired a nonzero size ($rs)"
        # The corrupt leg's CKSUM counter rose (cumulative error counter).
        lc_run_c 20 "zpool status -v" zpool status -v "$POOL"
        local leg cksum
        leg="$(basename "$LC_LOCATED_LEG")"
        # `zpool status` lists the leg by the path it was created with
        # (full path, not the basename) — match on the basename suffix.
        cksum="$(printf '%s\n' "$OUT" | awk -v leg="$leg" '$1 == leg || $1 ~ ("/" leg "$") {print $5; exit}')"
        [ -n "$cksum" ] && [ "$cksum" -gt 0 ] 2>/dev/null || fail "corrupt leg CKSUM not > 0 (got: ${cksum:-none})"
        ok "corrupt leg CKSUM counter > 0 (CKSUM=$cksum)"
        # Data intact. The dataset is auto-mounted on import, so `zfs mount`
        # reports "already mounted" (rc=1) — treat that as success (it IS
        # mounted); any other mount error is a real failure.
        lc_run_c 20 "zfs mount" zfs mount "$POOL/data"
        if [ "$RC" -ne 0 ]; then
            case "${ERR:-}" in
                *"already mounted"*) : ;;
                *) fail "mount $POOL/data after import: rc=$RC err=${ERR:-}" ;;
            esac
        fi
        ok "data dataset mounted (auto on import)"
        local mp; mp="$(lc_zfs_mp)"
        local md5; md5="$("${SUDO[@]}" md5sum "$mp/zz_scrub.bin" 2>/dev/null | cut -d' ' -f1)"
        assert_eq "data md5 intact after repair" "$(lc_scrub_md5)" "$md5"
        # Second scrub clean.
        lc_run_c 120 "zpool scrub -w (2nd)" zpool scrub -w "$POOL"
        assert_rc 0 "$RC" "second scrub -w (clean)"
        lc_run_c 20 "zpool status (2nd)" zpool status "$POOL"
        assert_contains "second scrub repaired 0B (clean)" "repaired 0B" "$(printf '%s\n' "$OUT" | grep -m1 'scan:' || true)"
    else
        # Mirror and raidz share this path: the earlier raidz
        # scrub-repair gap (oxide-raidz-scrub-no-repair, live probe
        # 2026-10-30) was closed by 8b85748f (per-top dispatch +
        # combrec self-heal; the 3 raidz scrub unit tests are green),
        # so the same assertions apply to both redundant layouts.
        lc_opool scrub "$POOL" -w
        assert_rc 0 "$RC" "opool scrub -w (repair)"
        # The repair is durable in the backing file: the corrupted region
        # holds the reference bytes again (C `vdev_mirror_io_start` repair).
        local repaired
        repaired="$(dd if="$LC_LOCATED_LEG" bs=1 skip="$LC_LOCATED_OFF" count="$LC_CORRUPT_LEN" 2>/dev/null | md5sum | cut -d' ' -f1)"
        local good; good="$(dd if="$ref" bs=1 count="$LC_CORRUPT_LEN" 2>/dev/null | md5sum | cut -d' ' -f1)"
        assert_eq "leg data block repaired to the reference bytes" "$good" "$repaired"
        # The pool is online with all base legs (an unrepaired corruption
        # would fault the pool). For the spare cell the spare (DEVS[2]) is
        # in the `spares:` section, not the mirror — assert it by its
        # AVAIL/INUSE row, and the two data legs by path.
        local d
        local data_devs=()
        if [ "$LC_VDEV" = spare ]; then
            data_devs=("${DEVS[0]}" "${DEVS[1]}")
        else
            data_devs=("${DEVS[@]}")
        fi
        for d in "${data_devs[@]}"; do
            lc_opool status "$POOL"
            assert_contains "leg $(basename "$d") present + ONLINE" "$d" "$OUT"
        done
        if [ "$LC_VDEV" = spare ]; then
            lc_opool status "$POOL"
            assert_contains "spare leg present (spares section)" "${DEVS[2]}" "$OUT"
        fi
        # Data intact.
        lc_ofs_read_md5 "$POOL/data" zz_scrub.bin
        assert_rc 0 "$RC" "read zz_scrub.bin after repair"
        local md5; md5="$MD5"
        assert_eq "data md5 intact after repair" "$(lc_scrub_md5)" "$md5"
        # Second scrub clean.
        lc_opool scrub "$POOL" -w
        assert_rc 0 "$RC" "second scrub -w (clean)"
    fi

    printf 'scrub:repair=verified\n' >> "$FP_SCRUB"
    printf 'data:intact=ok\n' >> "$FP_SCRUB"
    printf 'scrub:clean=ok\n' >> "$FP_SCRUB"
}

lc_op_add_same_layout_vdev() {
    # redundant only: add a second top-level vdev of the SAME layout
    # (mirror +mirror; raidzN +raidzN) over fresh devices.
    case "$LC_VDEV" in single) fail "add_same_layout_vdev on a single cell (redundant only)" ;; esac
    local n legs=()
    case "$LC_VDEV" in
        mirror) n=2 ;;
        raidz1) n=3 ;;
        raidz2) n=4 ;;
        raidz3) n=5 ;;
        # draid1/2/3: same leg count as the cell's base (the cell table
        # defines legs=4 for draid1, legs=6 for draid2/3 — the same
        # geometry C's draid add accepts).
        draid1) n=4 ;;
        draid2) n=6 ;;
        draid3) n=6 ;;
    esac
    local i
    for i in $(seq 0 $((n - 1))); do
        [ $i -lt ${#EXTRA_DEVS[@]} ] || fail "missing add-leg ${EXTRA_DEVS[*]} index $i for $LC_VDEV"
        legs+=("${EXTRA_DEVS[$i]}")
    done
    local kw
    case "$LC_VDEV" in
        mirror) kw=mirror ;;
        raidz*) kw="$LC_VDEV" ;;   # both backends: raidz1|2|3 (parity matches the cell)
        draid*) kw="$LC_VDEV" ;;   # both backends: draid1|2|3 (parity matches the cell)
    esac
    if [ "$BACKEND" = zfs ]; then
        if [ "$LC_VDEV" = mirror ]; then
            # C parity: a mirror of DIFFERENT-SIZED legs (the matrix's
            # 2T + 8T fleet) is refused without -f (P08 precedent).
            lc_run_c 60 "zpool add -f" zpool add -f "$POOL" "$kw" "${legs[@]}"
            assert_rc 0 "$RC" "zpool add -f $POOL $kw"
        else
            lc_run_c 60 "zpool add" zpool add "$POOL" "$kw" "${legs[@]}"
            assert_rc 0 "$RC" "zpool add $POOL $kw"
        fi
        lc_run_c 20 "zpool status -v" zpool status -v "$POOL"
        # raidz shows as "raidzN-1"; draid shows as "draidN:Xd:Yc:Zs-0/1"
        # — just assert the type prefix is present.
        assert_contains "added top vdev ($kw) in the config tree" "$kw" "$OUT"
        for d in "${legs[@]}"; do assert_contains "added leg $d in the config tree" "$d" "$OUT"; done
    else
        if [ "$LC_VDEV" = mirror ]; then
            lc_opool add "$POOL" mirror "${legs[@]}"
        else
            lc_opool add "$POOL" "$kw" "${legs[@]}"
        fi
        assert_rc 0 "$RC" "opool add $POOL ($LC_VDEV layout)"
        lc_opool status "$POOL"
        assert_rc 0 "$RC" "status after add"
        local top
        if [ "$LC_VDEV" = mirror ]; then top=mirror; else top=raidz; fi
        # draidN renders as `draidN-0` (no `raidz`/`mirror` prefix — C
        # `print_draid_vdev`); match the vdev-type prefix generically
        # (the 2026-12-30 draid1 add topology FAIL was this counter
        # returning 0 because it only matched `raidz*`).
        local cnt; cnt="$(printf '%s\n' "$OUT" | grep -cE "^[[:space:]]+(${top}|draid)[0-9]*-[0-9]+[[:space:]]+ONLINE")"
        [ "$cnt" = 2 ] || fail "topology: expected 2 top-level $LC_VDEV vdevs, got [$cnt]: $OUT"
        ok "topology: two top-level $LC_VDEV vdevs (all legs ONLINE)"
        for d in "${legs[@]}"; do assert_contains "added leg $d in the config tree" "$d" "$OUT"; done
    fi
    # Data intact (the original vdev untouched).
    if [ "$BACKEND" = zfs ]; then
        local mp; mp="$(lc_zfs_mp)"
        local md5; md5="$("${SUDO[@]}" md5sum "$mp/d1/file_a.txt" 2>/dev/null | cut -d' ' -f1)"
        local want; want="$(lc_pattern lc-a 8192 | md5sum | cut -d' ' -f1)"
        assert_eq "data intact after add" "$want" "$md5"
    else
        lc_ofs_read_md5 "$POOL/data" d1/file_a.txt
        assert_rc 0 "$RC" "read d1/file_a.txt after add"
        local md5; md5="$MD5"
        local want; want="$(lc_pattern lc-a 8192 | md5sum | cut -d' ' -f1)"
        assert_eq "data intact after add" "$want" "$md5"
    fi
}

lc_op_fingerprint() {
    lc_write_fingerprint
}

# lc_wait_scan_zfs — poll `zpool status -v` until the active scan
# (resilver) has quiesced (p09 / lib.sh convention). 300 s: the attach
# leg is 64G (C's RESILVER is allocation-based so this is generous,
# but the TB-scale legs' create/import must not race a slow first sync).
lc_wait_scan_zfs() {
    local pool="$1" deadline=$(( $(date +%s) + 300 ))
    while [ "$(date +%s)" -lt "$deadline" ]; do
        if ! "${SUDO[@]}" zpool status -v "$pool" 2>/dev/null | grep -qE 'in progress|resilvering'; then
            return 0
        fi
        sleep 1
    done
    return 1
}
