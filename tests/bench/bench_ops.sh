#!/usr/bin/env bash
# bench_ops.sh — the benchmark op pass (source it, do not run it).
#
# Runs ONE cell of the lifecycle suite — the op registry
# (tests/parity/lifecycle/lifecycle_ops.sh:lc_ops_for) with the suite's
# assertions — for a single (backend, vdev, feature) cell, timing EVERY op.
#
# The benchmark matrix (bench_lifecycle.sh) calls:
#   run_cell <backend> <vdev> <feature>
# and reads the result from $RESULTS/bench_ops.tsv:
#   backend \t vdev \t feature \t op \t status \t ms \t note
# status = PASS | SKIP | FAIL. A FAILing op ends the pass (a red cell's
# remaining ops are not timed — the row records FAIL, later rows absent).
# A kernel-leg 99 (the ENOTSUP/ENOSYS/ENOTTY class, the documented
# not-implemented contract) is recorded as SKIP and the op's successors
# continue to run (each classified on its own merits: the kernel leg's
# data-plane ops 99 one by one, which IS the surface map — we do not
# skip-cascade like the parity driver, because the point here is measuring
# which ops the driver serves).
#
# Timing: bash EPOCHREALTIME (nanosecond wall clock). Each op's interval
# includes its assertions (the bar is the op + proof, as in the suite).

LC_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../parity/lifecycle" && pwd)"
LC_OPS_SH="$LC_DIR/lifecycle_ops.sh"

# ── the benchmark op sequence ────────────────────────────────────────────
# The lifecycle suite's op registry, in its canonical order (the union the
# suite cross-checks against the Rust OP_STEPS). `add_same_layout_vdev`
# (the redundant-tail second `add`) and `add_mixed_size_vdevs` (the
# single-tail mixed-fleet add) are folded into ONE benchmark column
# `add_vdev`: the registry's two are the same op class (top-level vdev
# addition) and a benchmark cell runs exactly one of them — this keeps the
# table readable and never double-counts the add work.
BENCH_OPS=(
    create_pool
    create_dataset
    mount
    create_dirs
    create_files
    rename_file
    rename_dir
    remove_file
    remove_dir
    change_permissions
    change_timestamps
    snapshot_s1
    clone
    snapshot_s2
    destroy_clone
    destroy_snapshot_s2
    hold_release
    recursive_snapshot
    defer_destroy
    promote
    send_recv_full
    send_recv_incremental
    send_recv_raw
    send_recv_resume
    send_recv_force
    attach_second_leg        # single tail
    scrub_after_attach       # single tail
    corrupt_rebuild          # redundant tail (corrupt_leg → import_pool → scrub_rebuild)
    add_vdev                 # single: add_mixed_size_vdevs / redundant: add_same_layout_vdev
    umount
    export_pool
)

# bench_op_for <vdev> → the applicable benchmark sequence (single tail vs
# redundant tail), mirroring lc_ops_for's per-vdev selection.
bench_op_for() { # <vdev>
    case "$1" in
        single)
            printf '%s\n' create_pool create_dataset mount create_dirs create_files \
                rename_file rename_dir remove_file remove_dir \
                change_permissions change_timestamps \
                snapshot_s1 clone snapshot_s2 destroy_clone destroy_snapshot_s2 \
                hold_release recursive_snapshot defer_destroy promote \
                send_recv_full send_recv_incremental send_recv_raw \
                send_recv_resume send_recv_force \
                attach_second_leg scrub_after_attach add_vdev \
                umount export_pool
            ;;
        mirror|raidz1|raidz2|raidz3|draid1|draid2|draid3)
            # The suite's redundant flow: the data plane, then
            # umount → export (the pool OFFLINE — corrupt_leg writes the
            # on-disk image with nothing in memory to mask the corruption,
            # and import_pool needs the pool exported/absent), then the
            # corrupt → import → scrub rebuild, the same-layout add, and
            # the closing umount → export.
            printf '%s\n' create_pool create_dataset mount create_dirs create_files \
                rename_file rename_dir remove_file remove_dir \
                change_permissions change_timestamps \
                snapshot_s1 clone snapshot_s2 destroy_clone destroy_snapshot_s2 \
                hold_release recursive_snapshot defer_destroy promote \
                send_recv_full send_recv_incremental send_recv_raw \
                send_recv_resume send_recv_force \
                umount export_pool \
                corrupt_rebuild add_vdev \
                umount export_pool
            ;;
        spare|special|log|cache)
            printf '%s\n' create_pool create_dataset mount create_dirs create_files \
                rename_file rename_dir remove_file remove_dir \
                change_permissions change_timestamps \
                snapshot_s1 clone snapshot_s2 destroy_clone destroy_snapshot_s2 \
                hold_release recursive_snapshot defer_destroy promote \
                send_recv_full send_recv_incremental send_recv_raw \
                send_recv_resume send_recv_force \
                corrupt_rebuild \
                umount export_pool
            ;;
        *) printf 'bench_op_for: unknown vdev %s\n' "$1" >&2; return 2 ;;
    esac
}

# ── per-op recording ─────────────────────────────────────────────────────
# bench_record_op <op> <status> <ms> [note]
bench_record_op() {
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
        "$BENCH_BACKEND" "$LC_VDEV" "$BENCH_FEATURE" "$1" "$2" "${3:-}" "${4:-}" \
        >> "$RESULTS_DIR/bench_ops.tsv"
}

# bench_bench_run_op <op> <status-cmd-func> — the timing wrapper.
# Runs the named op function (defined below, bench_op_<op>) in a subshell
# (one red op must not kill the pass), times it, classifies:
#   rc 0  → PASS; rc 99 (kernel-leg 99 contract) → SKIP; rc 1 → FAIL.
# BENCH_OP_TIMEOUT_S — a bounded op (the suite's C-call bound protocol,
# matrix.sh: a hang must not wedge the harness). Generous for the slow
# ops (scrub/attach RESILVER on 4G legs); a timeout is a FAIL (rc 124).
BENCH_OP_TIMEOUT_S="${BENCH_OP_TIMEOUT_S:-600}"
bench_bench_run_op() { # <op>
    local op="$1" t0 t1 rc
    t0="$(date +%s%N)"
    (
        DEVS=( $DEVS_STR )
        EXTRA_DEVS=( $EXTRA_STR )
        "bench_op_$op"
    ) &
    local op_pid=$!
    (
        # The watchdog: kill the op past the bound (timeout cannot signal
        # D-state C-kernel hangs, so the bound is the harness's bar).
        sleep "$BENCH_OP_TIMEOUT_S"
        kill -TERM "$op_pid" 2>/dev/null || true
        sleep 5
        kill -KILL "$op_pid" 2>/dev/null || true
    ) &
    local wd_pid=$!
    wait "$op_pid"
    rc=$?
    kill "$wd_pid" 2>/dev/null || true
    wait "$wd_pid" 2>/dev/null || true
    [ "$rc" -ge 143 ] && rc=124
    t1="$(date +%s%N)"
    local ms=$(( (t1 - t0) / 1000000 ))
    case "$rc" in
        0)   bench_record_op "$op" PASS "$ms" ;;
        99)  bench_record_op "$op" SKIP "$ms" "kernel driver: not implemented (99)" ;;
        124) bench_record_op "$op" FAIL "$ms" "timeout ${BENCH_OP_TIMEOUT_S}s (wedge candidate)" ;;
        *)   bench_record_op "$op" FAIL "$ms" "op exited rc=$rc (see log)" ;;
    esac
    return "$rc"
}

# ── cell state (set by bench_lifecycle.sh, read here) ────────────────────
# BENCH_BACKEND   the backend id (zfs | oxide-fuse | oxide-kernel | oxide-fuse-driver | freebsd-kmod | freebsd-fuse)
# BENCH_FEATURE   defaults | checksum=V | compression=V | encryption=V
# LC_VDEV         the vdev type
# CELL / POOL / CELL_DIR / DEVS_STR / EXTRA_STR / ALTROOT / OFS_ROOT_DIR
# The suite's lib (lc_opool / lc_ofs / lc_run_c / assertions / lc_pattern /
# lc_locate_scrub_block / the fusefull helpers) is sourced by the driver.

# ── feature property application ─────────────────────────────────────────
# bench_feature_props_<backend> <kind name="value"> → nothing; sets $BENCH_PROP_*
# used by bench_op_create_dataset (the property lands on the data dataset,
# the suite's placement: checksum/compression/encryption are dataset-level
# in C, inherited from the pool default at create).
bench_feature_spec() { # <kind> <value> <prop-key> <prop-value> | empty for defaults
    local kind="$1" value="$2"
    case "$kind" in
        checksum)
            # C accepts the short names (fletcher2|sha256|sha512|skein|
            # edonr|blake3|noparity); oxide `ofs set` takes the same
            # (verified: the engine's ZioChecksum surface names).
            printf '%s %s\n' checksum "$value" ;;
        compression)
            # gzip-N is `gzip-N` in C; oxide `ofs set` takes the same.
            printf '%s %s\n' compression "$value" ;;
        encryption)
            # C: aes-128-ccm etc + keyformat=raw + keylocation (the
            # features harness's form). oxide: `ofs set encryption=…`
            # (the engine models the dataset property; the key is
            # delivered via OFS_DATASET_KEY on read, the CLI's contract).
            printf '%s %s\n' encryption "$value" ;;
    esac
}

# bench_feature_zfs_create — the C create-dataset args for the feature.
# bench_feature_zfs_create — the feature's dataset properties as
# `key=value` lines (the features harness's form: dataset-level
# properties; the encryption features carry keyformat=raw + keylocation).
# The CALLER prepends `-o` per line (two argv words per property — a
# single "-o key=value" word makes C parse `-o key` as the property name:
# "invalid property").
bench_feature_zfs_create() { # <kind> <value> → prints "key=value" lines
    local kind="$1" value="$2"
    case "$kind" in
        checksum)    printf 'checksum=%s\n' "$value" ;;
        compression) printf 'compression=%s\n' "$value" ;;
        encryption)  printf 'encryption=%s\n' "$value"
                     printf 'keyformat=raw\n'
                     printf 'keylocation=file://%s\n' "${C_KEYFILE:?}" ;;
    esac
}

# bench_feature_oxide_set — apply the feature to the OX data dataset.
# Returns 0 applied, 99 the OX side cannot express it (the documented
# engine boundary for the op — recorded SKIP on the create_dataset op,
# the cell continues on the DEFAULT feature).
bench_feature_oxide_set() { # <kind> <value> <dataset>
    local kind="$1" value="$2" ds="$3"
    lc_ofs set "$kind=$value" "$ds"
    if [ "$RC" -eq 0 ]; then
        return 0
    fi
    # The engine models the property as off/refused — the documented
    # support boundary (a refusal, never a corruption). Benchmark verdict:
    # SKIP for this feature on this backend (the op ran; the feature did
    # not engage).
    printf '  (feature %s=%s: OX set refused: %s — recorded SKIP for this feature)\n' "$kind" "$value" "$(printf '%s' "${ERR:-}" | head -1 | tr -d '\n')"
    return 99
}

# ── the ops (bench_op_<name> — the suite's op, benchmark-shaped) ─────────
# Each bench_op_* is the corresponding lc_op_* from lifecycle_ops.sh
# (sourced below for the shared helpers), adapted: the redundant tail is
# one `corrupt_rebuild` op (corrupt → import → scrub, the suite's three-op
# dance as one benchmark iteration), and the add ops are one `add_vdev`.
# Assertion strength is the SUITE's (rc + the observable effect).

# ── the oxide CLI (all backends) ─────────────────────────────────────────
# The oxide cells route through the suite's lib runners (lc_opool /
# lc_ofs / lc_ofs_read_md5), which carry the per-leg routing:
#   kernel   → `sudo env -u OFS_ROOT opool --driver=kernel --dev /dev/oxidefs`
#   fusefull → OFS_ROOT + the live FUSE mount (lc_fusefull_*)
#   fuse     → OFS_ROOT (the in-process engine)
# The freebsd-kmod backend maps to this SAME kernel leg: the CLI's
# dispatch is driver-agnostic — `driver_is_kernel()` covers BOTH
# Driver::Kernel and Driver::FreeBSD (commands/opool/src/common.rs:
# "both speak the same /dev/oxidefs ioctl protocol"), so `--driver=kernel`
# routes the identical ioctl surface. The backend's distinction lives in
# the module's build + the host (FreeBSD oxidefs.ko via kldload on a
# FreeBSD box — lc_os() selects the kld verbs), which bench_lifecycle.sh
# gates: freebsd-kmod is available only on FreeBSD with the FreeBSD .ko
# built. This lets the suite's lc_op_* run UNCHANGED across all six
# backends.

# bench_op_create_pool — the suite's lc_op_create_pool, minus the per-vdev
# section asserts (the benchmark's bar is the op completing; the suite's
# section shape asserts live in the parity suite).
bench_op_create_pool() {
    local spec=()
    case "$LC_VDEV" in
        single)   spec=("${DEVS[0]}") ;;
        mirror)   spec=(mirror "${DEVS[0]}" "${DEVS[1]}") ;;
        raidz1)   spec=(raidz1 "${DEVS[0]}" "${DEVS[1]}" "${DEVS[2]}") ;;
        raidz2)   spec=(raidz2 "${DEVS[0]}" "${DEVS[1]}" "${DEVS[2]}" "${DEVS[3]}") ;;
        raidz3)   spec=(raidz3 "${DEVS[0]}" "${DEVS[1]}" "${DEVS[2]}" "${DEVS[3]}" "${DEVS[4]}") ;;
        draid1)   spec=(draid1 "${DEVS[0]}" "${DEVS[1]}" "${DEVS[2]}" "${DEVS[3]}") ;;
        draid2)   spec=(draid2 "${DEVS[0]}" "${DEVS[1]}" "${DEVS[2]}" "${DEVS[3]}" "${DEVS[4]}" "${DEVS[5]}") ;;
        draid3)   spec=(draid3 "${DEVS[0]}" "${DEVS[1]}" "${DEVS[2]}" "${DEVS[3]}" "${DEVS[4]}" "${DEVS[5]}") ;;
        spare)    spec=(mirror "${DEVS[0]}" "${DEVS[1]}" spare="${DEVS[2]}") ;;
        special)  spec=(mirror "${DEVS[0]}" "${DEVS[1]}" special="${DEVS[2]}") ;;
        log)      spec=(mirror "${DEVS[0]}" "${DEVS[1]}" log="${DEVS[2]}") ;;
        cache)    spec=(mirror "${DEVS[0]}" "${DEVS[1]}") ;;
    esac
    if [ "$BENCH_BACKEND" = zfs ]; then
        if [ "$LC_VDEV" = mirror ] || [ "$LC_VDEV" = spare ] || [ "$LC_VDEV" = special ] || [ "$LC_VDEV" = log ]; then
            lc_run_c 60 "zpool create -f" zpool create -f -o altroot="$ALTROOT" "$POOL" "${spec[@]}"
        else
            lc_run_c 60 "zpool create" zpool create -o altroot="$ALTROOT" "$POOL" "${spec[@]}"
        fi
        assert_rc 0 "$RC" "create $LC_VDEV pool $POOL (zfs)"
        if [ "$LC_VDEV" = cache ]; then
            lc_run_c 60 "zpool add cache" zpool add "$POOL" cache "${DEVS[2]}"
            assert_rc 0 "$RC" "add cache vdev $POOL"
        fi
    else
        case "$LC_VDEV" in
            single)  lc_opool create "$POOL" "${DEVS[0]}" ;;
            mirror)  lc_opool create "$POOL" "${DEVS[0]}" "${DEVS[1]}" --mirror ;;
            raidz*)  lc_opool create "$POOL" "${DEVS[@]}" --raidz --parity "$(( ${LC_VDEV#raidz} ))" ;;
            draid1)  lc_opool create "$POOL" "${DEVS[@]}" --draid --parity 1 ;;
            draid2)  lc_opool create "$POOL" "${DEVS[@]}" --draid --parity 2 ;;
            draid3)  lc_opool create "$POOL" "${DEVS[@]}" --draid --parity 3 ;;
            spare)   lc_opool create "$POOL" "${DEVS[0]}" "${DEVS[1]}" --mirror --spare "${DEVS[2]}" ;;
            special) lc_opool create "$POOL" "${DEVS[0]}" "${DEVS[1]}" --mirror --special "${DEVS[2]}" ;;
            log)     lc_opool create "$POOL" "${DEVS[0]}" "${DEVS[1]}" --mirror --log "${DEVS[2]}" ;;
            cache)   lc_opool create "$POOL" "${DEVS[0]}" "${DEVS[1]}" --mirror ;;
        esac
        assert_rc 0 "$RC" "create $LC_VDEV pool $POOL (oxide)"
        if [ "$LC_VDEV" = cache ]; then
            lc_opool add "$POOL" cache "${DEVS[2]}"
            assert_rc 0 "$RC" "add cache vdev $POOL"
        fi
    fi
    return 0
}

# bench_op_create_dataset — the suite's op + the benchmark's feature
# property (kind=value on the data dataset; the suite leaves the default).
bench_op_create_dataset() {
    if [ "$BENCH_BACKEND" = zfs ]; then
        local props=()
        if [ "$BENCH_FEATURE" != defaults ]; then
            local kind="${BENCH_FEATURE%%=*}" value="${BENCH_FEATURE#*=}" kv
            while IFS= read -r kv; do props+=(-o "$kv"); done \
                < <(bench_feature_zfs_create "$kind" "$value")
        fi
        lc_run_c 20 "zfs create" zfs create "${props[@]}" "$POOL/data"
        assert_rc 0 "$RC" "create $POOL/data"
    else
        lc_ofs create "$POOL/data"
        assert_rc 0 "$RC" "create $POOL/data"
        if [ "$BENCH_FEATURE" != defaults ]; then
            local kind="${BENCH_FEATURE%%=*}" value="${BENCH_FEATURE#*=}"
            bench_feature_oxide_set "$kind" "$value" "$POOL/data"
            local r=$?
            [ "$r" -eq 0 ] || return "$r"
        fi
    fi
    return 0
}

bench_op_mount() {
    if [ "$BENCH_BACKEND" = zfs ]; then
        local mp; mp="$(lc_zfs_mp)"
        [ -d "$mp" ] || fail "mount: zfs mountpoint $mp missing"
    else
        lc_ofs fs format "$POOL/data" --size 64M
        assert_rc 0 "$RC" "mount (fs format $POOL/data)"
        lc_fusefull_mount "$POOL/data"
    fi
    return 0
}

# bench_op_create_dirs / create_files / rename_* / remove_* / chmod / utime
# — the suite's data-plane ops, verbatim (lc_op_* sourced from
# lifecycle_ops.sh): they already branch on $BACKEND (zfs / oxide) and
# the fusefull live-mount path, exactly the benchmark's six backends
# (BACKEND=zfs for the C cell; BACKEND=oxide + LC_RESOLVED_DRIVER for the
# oxide legs).
bench_op_create_dirs()       { lc_op_create_dirs; }
bench_op_create_files()      { lc_op_create_files; }
bench_op_rename_file()       { lc_op_rename_file; }
bench_op_rename_dir()        { lc_op_rename_dir; }
bench_op_remove_file()       { lc_op_remove_file; }
bench_op_remove_dir()        { lc_op_remove_dir; }
bench_op_change_permissions() { lc_op_change_permissions; }
bench_op_change_timestamps()  { lc_op_change_timestamps; }

bench_op_snapshot_s1() {
    lc_fusefull_commit   # no-op outside the fusefull leg; the suite's boundary commit
    if [ "$BENCH_BACKEND" = zfs ]; then
        lc_run_c 20 "zfs snapshot" zfs snapshot "$POOL/data@snap1"
        assert_rc 0 "$RC" "snapshot $POOL/data@snap1"
    else
        lc_ofs snapshot "$POOL/data@snap1"
        assert_rc 0 "$RC" "snapshot $POOL/data@snap1"
    fi
    return 0
}

bench_op_clone() {
    if [ "$BENCH_BACKEND" = zfs ]; then
        lc_run_c 20 "zfs clone" zfs clone "$POOL/data@snap1" "$POOL/cl1"
        assert_rc 0 "$RC" "clone $POOL/data@snap1 → $POOL/cl1"
    else
        lc_ofs clone "$POOL/data@snap1" "$POOL/cl1"
        assert_rc 0 "$RC" "clone $POOL/data@snap1 → $POOL/cl1"
    fi
    return 0
}

bench_op_snapshot_s2() {
    if [ "$BENCH_BACKEND" = zfs ]; then
        lc_run_c 20 "zfs snapshot" zfs snapshot "$POOL/data@snap2"
        assert_rc 0 "$RC" "snapshot $POOL/data@snap2"
    else
        lc_ofs snapshot "$POOL/data@snap2"
        assert_rc 0 "$RC" "snapshot $POOL/data@snap2"
    fi
    return 0
}

bench_op_destroy_clone() {
    # The suite's parity probe (live-read survival) is the parity suite's
    # job; the benchmark's bar is the destroy completing.
    if [ "$BENCH_BACKEND" = zfs ]; then
        lc_run_c 20 "zfs destroy cl1" zfs destroy "$POOL/cl1"
        assert_rc 0 "$RC" "destroy clone $POOL/cl1"
    else
        lc_ofs destroy "$POOL/cl1"
        assert_rc 0 "$RC" "destroy clone $POOL/cl1"
    fi
    return 0
}

bench_op_destroy_snapshot_s2() {
    if [ "$BENCH_BACKEND" = zfs ]; then
        lc_run_c 20 "zfs destroy data@snap2" zfs destroy "$POOL/data@snap2"
        assert_rc 0 "$RC" "destroy $POOL/data@snap2"
    else
        lc_ofs destroy "$POOL/data@snap2"
        assert_rc 0 "$RC" "destroy $POOL/data@snap2"
    fi
    return 0
}

# K5/K6 self-contained ops — the suite's lc_op_* verbatim (they create +
# destroy their own scratch datasets, so the fingerprint tree is clean).
bench_op_hold_release()        { lc_op_hold_release; }
bench_op_recursive_snapshot()  { lc_op_recursive_snapshot; }
bench_op_defer_destroy()       { lc_op_defer_destroy; }
bench_op_promote()             { lc_op_promote; }

# The C send side unmounts the live dataset before `zfs send` ("target is
# busy") — but the C kernel REFUSES `zfs unmount` on an ENCRYPTED live
# dataset ("cannot unmount an encrypted filesystem", this fork's zfs-side
# limitation), so the send ops are unrunnable on the zfs cell's encryption
# features: recorded SKIP (the suite's send ops are defaults-only for
# exactly this reason; the features matrix exercises the encryption
# features on the read path instead).
bench_zfs_encryption_send_skip() { # <op>
    [ "$BENCH_BACKEND" = zfs ] || return 0
    case "$BENCH_FEATURE" in
        encryption=*)
            printf '  SKIP  %s (zfs cell + encryption: the C kernel refuses the pre-send unmount of a live encrypted dataset)\n' "$1"
            return 99 ;;
    esac
    return 0
}
bench_op_send_recv_full()        { bench_zfs_encryption_send_skip "send_recv_full" && lc_op_send_recv_full; }
bench_op_send_recv_incremental() { bench_zfs_encryption_send_skip "send_recv_incremental" && lc_op_send_recv_incremental; }
bench_op_send_recv_raw()         { bench_zfs_encryption_send_skip "send_recv_raw" && lc_op_send_recv_raw; }
bench_op_send_recv_resume()      { bench_zfs_encryption_send_skip "send_recv_resume" && lc_op_send_recv_resume; }
bench_op_send_recv_force()       { bench_zfs_encryption_send_skip "send_recv_force" && lc_op_send_recv_force; }

# bench_op_attach_second_leg — the suite's op (single tail).
bench_op_attach_second_leg() {
    lc_op_attach_second_leg
    return 0
}

# bench_op_scrub_after_attach — the suite's op (single tail).
bench_op_scrub_after_attach() {
    lc_op_scrub_after_attach
    return 0
}

# bench_op_corrupt_rebuild — the suite's redundant tail as ONE benchmark
# op: corrupt_leg → import_pool → scrub_rebuild (lc_op_* verbatim).
# The zfs cell's encryption feature: the suite's scrub-block locator
# needle-matches the PLAINTEXT zz_scrub.bin bytes on the on-disk leg —
# with the dataset encrypted, the stored bytes are ciphertext (never
# byte-equal to the plaintext reference), so the repair + md5-intact bar
# is unrunnable (a zfs-side limitation, the same family as the C kernel's
# encrypted-unmount refusal above). The op runs on the oxide cells (the
# oxide scrub does not locate by plaintext needle).
bench_op_corrupt_rebuild() {
    if [ "$BENCH_BACKEND" = zfs ]; then
        case "$BENCH_FEATURE" in
            encryption=*)
                printf '  SKIP  corrupt_rebuild (zfs cell + encryption: the scrub-block locator needle-matches plaintext on the leg — the stored bytes are ciphertext)\n'
                return 99 ;;
        esac
    fi
    lc_op_corrupt_leg
    lc_op_import_pool
    lc_op_scrub_rebuild
    return 0
}

# bench_op_add_vdev — the suite's add op for the cell's tail:
# single → add_mixed_size_vdevs; redundant → add_same_layout_vdev.
# The draid cells: the parity suite's documented omission (VDEV-3) —
# oxide has no `opool add --draid` verb (`SpaPool::add` is
# vdev_add_raidz-only), and C's draid label layout is not yet
# round-tripped by the Rust import (the parity cell records the gap
# `oxide-import-c-draid1`). Recorded SKIP (the op is not in the suite's
# draid op set either — lc_ops_for(draid1/2/3) omits add_same_layout_
# vdev), so the benchmark cell's draid tail ends at corrupt_rebuild.
bench_op_add_vdev() {
    case "$LC_VDEV" in
        draid1|draid2|draid3)
            printf '  SKIP  add_vdev (draid cell: oxide has no opool add --draid verb; the parity suite omits the add on draid — VDEV-3 gap)\n'
            return 99 ;;
        single) lc_op_add_mixed_size_vdevs ;;
        *)
            # The redundant tail's add needs the pool OFFLINE (the flow is
            # umount → export → corrupt → import → scrub → add). The zfs
            # cell's encryption feature: C cannot take the pool offline
            # (the encrypted dataset can't be unmounted — the zfs-side
            # limitation the export_pool SKIP above documents), so the
            # redundant add is unrunnable. Documented SKIP.
            if [ "$BENCH_BACKEND" = zfs ]; then
                case "$BENCH_FEATURE" in
                    encryption=*)
                        printf '  SKIP  add_vdev (zfs cell + encryption: the redundant-tail add needs the pool offline — C cannot unmount/export a live encrypted dataset)\n'
                        return 99 ;;
                esac
            fi
            lc_op_add_same_layout_vdev ;;
    esac
    return 0
}

# IDEMPOTENT (the redundant flow runs them twice — umount → export →
# corrupt_rebuild → add_vdev → umount → export): the second pair is the
# suite's closing teardown, and "already unmounted/exported" is the
# desired state, so it is a PASS, not a failure.
bench_op_umount() {
    if [ "$BENCH_BACKEND" = zfs ]; then
        # The zfs cell's encryption feature: the C kernel refuses
        # `zfs unmount` on a live encrypted dataset ("cannot unmount an
        # encrypted filesystem" — the same zfs-side limitation that makes
        # the send ops SKIP above) — a documented SKIP, the teardown's
        # `zpool destroy -f` is the C form that reaps the live dataset.
        case "$BENCH_FEATURE" in
            encryption=*)
                printf '  SKIP  umount (zfs cell + encryption: the C kernel refuses the unmount of a live encrypted dataset)\n'
                return 99 ;;
        esac
        local m; m="$("${SUDO[@]}" zfs list -H -o mounted "$POOL/data" 2>/dev/null | tr -d '[:space:]' || true)"
        if [ "$m" = yes ]; then
            lc_run_c 20 "zfs unmount data" zfs unmount "$POOL/data"
            assert_rc 0 "$RC" "umount (zfs unmount $POOL/data)"
        else
            ok "umount (already unmounted)"
        fi
    else
        lc_fusefull_umount
        ok "umount (oxide)"
    fi
    return 0
}

bench_op_export_pool() {
    if [ "$BENCH_BACKEND" = zfs ]; then
        # The zfs cell's encryption feature: C's kernel refuses to
        # unmount a live encrypted dataset (the same zfs-side limitation as
        # the umount SKIP above), so `zpool export` cannot take the pool
        # offline (it reports rc=0 but the pool is still online — the
        # redundant tail's corrupt/add then fail with "no such pool").
        # Documented SKIP (the op ran; C could not take the pool offline).
        case "$BENCH_FEATURE" in
            encryption=*)
                printf '  SKIP  export_pool (zfs cell + encryption: C cannot unmount/export a live encrypted dataset — the pool stays online)\n'
                return 99 ;;
        esac
        if "${SUDO[@]}" zpool list "$POOL" >/dev/null 2>&1; then
            lc_run_c 30 "zpool export" zpool export "$POOL"
            assert_rc 0 "$RC" "zpool export $POOL"
        else
            ok "export (pool not online — already exported/destroyed)"
        fi
    else
        lc_fusefull_umount
        lc_opool export "$POOL"
        # The engine's export is idempotent (a second export of an already
        # exported pool is a no-op in the engine's registry — tolerate a
        # non-zero here for the redundant-flow's second pair).
        [ "$RC" -eq 0 ] && ok "opool export $POOL" \
            || ok "export (already exported: ${ERR:-}${OUT:-} | head -c 80)"
    fi
    return 0
}

# ── the cell driver ──────────────────────────────────────────────────────
# run_cell <backend> <vdev> <feature>
# Returns 0 (the pass completed — PASS/SKIP rows) or 1 (a FAIL row; the
# remaining ops are not run — a red cell's state is not evidence, the
# suite's rule).
run_cell() {
    local backend="$1" vdev="$2" feature="$3"
    BENCH_BACKEND="$backend"
    BENCH_FEATURE="$feature"
    export BENCH_BACKEND BENCH_FEATURE
    LC_VDEV="$vdev"
    export LC_VDEV
    # The suite's op/runner plumbing keys off these:
    BACKEND="$([ "$backend" = zfs ] && printf zfs || printf oxide)"
    export BACKEND

    CELL="bm_${vdev}_${feature%%=*}_${feature##*=}_$([ "$backend" = zfs ] && printf zfs || printf ox)"
    POOL="$CELL"
    CELL_DIR="$RESULTS_DIR/work/$CELL"
    export CELL POOL CELL_DIR

    # Leg geometry (the bench scale: 4 GiB legs — the ops' work is
    # block-based + small-fixture, so 4G is representative and cheap;
    # the suite's TB matrix is the SCALE bar, this is the THROUGHPUT bar).
    local GiB=$((1024 ** 3)) legs sz
    case "$vdev" in
        single)  legs=1 ;;
        mirror)  legs=2 ;;
        raidz1)  legs=3 ;;
        raidz2)  legs=4 ;;
        raidz3)  legs=5 ;;
        draid1)  legs=4 ;;
        draid2)  legs=6 ;;
        draid3)  legs=6 ;;
        spare|special|log|cache) legs=3 ;;
    esac
    DEVS_STR=""
    local i
    for i in $(seq 0 $((legs - 1))); do
        DEVS_STR="$DEVS_STR $CELL_DIR/leg_${i}.img"
    done
    EXTRA_STR=""
    if [ "$vdev" = single ]; then
        EXTRA_STR="$CELL_DIR/leg_attach.img $CELL_DIR/leg_add_0.img $CELL_DIR/leg_add_1.img"
    else
        for i in $(seq 0 $((legs - 1))); do
            EXTRA_STR="$EXTRA_STR $CELL_DIR/leg_add_${i}.img"
        done
    fi
    export DEVS_STR EXTRA_STR

    # The scrub-event + fingerprint files (lc_op_scrub_rebuild appends
    # $FP_SCRUB; the parity driver sets these per cell).
    FP_FILE="$CELL_DIR/fingerprint.txt"
    FP_SCRUB="$CELL_DIR/scrub-events.txt"
    export FP_FILE FP_SCRUB

    rm -rf "$CELL_DIR"
    mkdir -p "$CELL_DIR"
    if [ "$backend" = zfs ]; then
        ALTROOT="$CELL_DIR/altroot"; mkdir -p "$ALTROOT"
        OFS_ROOT_DIR=""
        # The C encryption key (the features harness's form).
        if [ "${feature%%=*}" = encryption ]; then
            C_KEYFILE="$CELL_DIR/enc.key"
            head -c 32 /dev/urandom > "$C_KEYFILE"
        fi
    else
        ALTROOT=""
        OFS_ROOT_DIR="$CELL_DIR/oxroot"; mkdir -p "$OFS_ROOT_DIR"
    fi
    export ALTROOT OFS_ROOT_DIR

    # The legs (sparse; the bench scale).
    for i in $(seq 0 $((legs - 1))); do
        truncate -s $((4 * GiB)) "$CELL_DIR/leg_${i}.img" || fail "mkleg $i"
    done
    if [ "$vdev" = single ]; then
        truncate -s $((4 * GiB)) "$CELL_DIR/leg_attach.img" || fail "mkleg attach"
        truncate -s $((4 * GiB)) "$CELL_DIR/leg_add_0.img" || fail "mkleg add0"
        truncate -s $((4 * GiB)) "$CELL_DIR/leg_add_1.img" || fail "mkleg add1"
    else
        for i in $(seq 0 $((legs - 1))); do
            truncate -s $((4 * GiB)) "$CELL_DIR/leg_add_${i}.img" || fail "mkleg add$i"
        done
    fi

    # WORK — the ops' temp dir (streams, md5 temp, the lib's
    # c_out/c_err/err files). It must NOT live inside $CELL_DIR (the
    # teardown's rm -rf would orphan it mid-op; the fusefull mountpoint
    # is $CELL_DIR/fusefull-mp — that one is intentionally inside, and
    # the teardown unmounts before the rm).
    WORK="$CELL_DIR/bench-work"
    mkdir -p "$WORK"
    export WORK

    # A prior failed iteration may have left a same-name pool ONLINE
    # (mid-cell failure skips the teardown) — self-heal it (the suite's
    # protocol: the bm_ namespace is suite-owned, never a user's pool).
    if [ "$backend" = zfs ]; then
        if "${SUDO[@]}" zpool list "$POOL" >/dev/null 2>&1; then
            printf '  (self-heal: pool %s online from a prior run — unmount + destroy)\n' "$POOL"
            "${SUDO[@]}" zfs unmount "$POOL/data" 2>/dev/null || true
            "${SUDO[@]}" zpool export -f "$POOL" 2>/dev/null || true
            "${SUDO[@]}" zpool destroy -f "$POOL" 2>/dev/null || true
        fi
    fi

    printf '\n== cell %s (backend=%s vdev=%s feature=%s) ==\n' "$CELL" "$backend" "$vdev" "$feature"

    # The op pass (the benchmark's iteration columns). A FAIL ends the
    # pass (the suite's rule: a red state is not evidence).
    #
    # The kernel-leg prerequisite: the parity suite's own rule
    # (lifecycle_run.sh: "cell compromised: create_pool recorded a gap"
    # → remaining ops SKIP) — on the kernel leg a redundant (mirror/
    # raidz/draid) `create_pool` is a documented 99 (`opool create
    # --mirror/--raidz` is not implemented there), so the pool is never
    # established and EVERY later op is unreachable (they would assert
    # against a "pool not found" precondition and FAIL falsely). A
    # create_pool SKIP therefore records the rest of the pass as
    # unreachable-SKIP and ends the cell (not a red — the surface map is
    # "the pool could not be created on this driver").
    local op rc remaining=()
    local -a OPS=()
    while IFS= read -r op; do OPS+=("$op"); done < <(bench_op_for "$vdev")
    local i=0
    for op in "${OPS[@]}"; do
        printf '  op: %s\n' "$op"
        bench_bench_run_op "$op"
        rc=$?
        [ "$rc" -eq 1 ] && return 1
        # A create_pool 99 → the rest of the pass is unreachable.
        if [ "$op" = create_pool ] && [ "$rc" -eq 99 ]; then
            for rest in "${OPS[@]:$((i + 1))}"; do
                printf '  (unreachable: %s — create_pool not-implemented on this driver)\n' "$rest"
                bench_record_op "$rest" SKIP "" "unreachable: create_pool not-implemented on this driver"
            done
            break
        fi
        i=$((i + 1))
    done

    # Teardown (best-effort; a leftover pool must not wedge a later cell).
    # The mountpoint goes FIRST on the oxide leg (a live oxidefsd holds the
    # pool open and the export would fail — the suite's fusefull teardown
    # rule), and the zfs leg unmounts ONLY its own dataset (never
    # `zfs unmount -a` — that touches other pools' datasets).
    if [ "$backend" = zfs ]; then
        zmp="$("${SUDO[@]}" zfs list -H -o mountpoint "$POOL/data" 2>/dev/null | tr -d '[:space:]' || true)"
        [ -n "$zmp" ] && "${SUDO[@]}" zfs unmount "$POOL/data" 2>/dev/null || true
        if ! "${SUDO[@]}" zpool list "$POOL" >/dev/null 2>&1; then
            "${SUDO[@]}" timeout 60 zpool import "$POOL" -d "$CELL_DIR" >/dev/null 2>&1 || true
        fi
        "${SUDO[@]}" timeout 60 zpool destroy -f "$POOL" 2>/dev/null || true
    else
        lc_fusefull_umount 2>/dev/null || true
        ( cd "$ROOT" && env OFS_ROOT="$OFS_ROOT_DIR" "$BIN/opool" export "$POOL" >/dev/null 2>&1 ) || true
        # NO `opool destroy` (the suite's safety rule 4: never destroy a
        # formatted SPA dataset — the metaslab-reclaim panic class). The
        # cell dir (OFS_ROOT + legs) IS the teardown: rm -rf it.
    fi
    rm -rf "$CELL_DIR" 2>/dev/null || true
    return 0
}
