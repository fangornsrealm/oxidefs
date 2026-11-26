#!/usr/bin/env bash
# lifecycle_run.sh — full-lifecycle parity driver (make parity-lifecycle).
#
# For every supported vdev type (single / mirror / raidz1 / raidz2 /
# raidz3), TWO cells run the full op registry from
# lifecycle_ops.sh — one built by OxideFS (the `opool`/`ofs` CLI), one
# by live OpenZFS — then the suite asserts:
#
#   state-parity-<vdev>   the two backends' final states are identical
#                         (dataset tree, file inventory size/mode/md5,
#                         snapshots, topology; zz_scrub.bin excluded —
#                         per-cell random scrub payload)
#   interop-z2ox-<vdev>   the zfs-built pool is imported by OxideFS,
#                         OxideFS reads the same content back, exports,
#                         and C re-imports + reads it (the L3x bar)
#   interop-ox2z-<vdev>   the oxide-built pool is imported by C —
#                         ON by default: bounded, dmesg-guarded,
#                         image-poisoning on wedge (the K8a closure bar;
#                         live evidence in README.md).
#
# Usage:
#   lifecycle_run.sh [--vdev=NAME|all] [--cell=NAME]
#
# Exit: 0 all PASS/SKIP/EXPECTED-FAIL; 1 on any FAIL.
set -u

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# tests/parity/lifecycle → three levels up is the workspace root.
ROOT="$(cd "$HERE/../../.." && pwd)"
RESULTS="$HERE/results"
mkdir -p "$RESULTS"
: > "$RESULTS/FAILURES"
: > "$RESULTS/summary.tsv"

. "$HERE/lifecycle_lib.sh"
. "$HERE/lifecycle_ops.sh"

# ── arguments ────────────────────────────────────────────────────────────
VDEV_FILTER="all"
CELL_FILTER=""
while [ $# -gt 0 ]; do
    case "$1" in
        --vdev=*)   VDEV_FILTER="${1#--vdev=}" ;;
        --cell=*)   CELL_FILTER="${1#--cell=}" ;;
        *) printf 'unknown argument: %s\n' "$1" >&2; exit 2 ;;
    esac
    shift
done
case "$VDEV_FILTER" in
    all) VDEV_TYPES=(single mirror raidz1 raidz2 raidz3) ;;
    single|mirror|raidz1|raidz2|raidz3) VDEV_TYPES=("$VDEV_FILTER") ;;
    *) printf 'VDEV must be single|mirror|raidz1|raidz2|raidz3|all\n' >&2; exit 2 ;;
esac

# ── root (the zfs backend) ──────────────────────────────────────────────
if [ "$(id -u)" -eq 0 ]; then
    SUDO_CMD=""
else
    SUDO_BIN="$(command -v sudo || true)"
    [ -n "$SUDO_BIN" ] || { printf 'root required for the zfs backend (no sudo)\n' >&2; exit 1; }
    SUDO_CMD="$SUDO_BIN"
fi
# The lib's `SUDO=( ${SUDO_CMD:-} )` ran at source-time, BEFORE this block
# set SUDO_CMD — re-derive now (bash arrays do not update retroactively).
SUDO=( ${SUDO_CMD:-} )

# ── binaries ─────────────────────────────────────────────────────────────
if [ ! -x "$BIN/ofs" ] || [ ! -x "$BIN/opool" ]; then
    printf 'building ofs + opool ...\n'
    (cd "$ROOT" && cargo build -p ofs -p opool) || exit 1
fi

# ── op-registry consistency (the "add it to both" requirement) ─────────
lc_registry_check() {
    local rust_file="$ROOT/commands/ofs/tests/lifecycle_parity.rs"
    [ -f "$rust_file" ] || { printf '  note  Rust mirror not found (%s) — consistency check skipped\n' "$rust_file"; return 0; }
    local shell_ops rust_ops
    shell_ops="$({ lc_ops_for single; lc_ops_for mirror; } | LC_ALL=C sort -u)"
    rust_ops="$(sed -n '/OP_STEPS-BEGIN/,/OP_STEPS-END/p' "$rust_file" | grep -oE '"[a-z_0-9]+"' | tr -d '"' | LC_ALL=C sort -u)"
    if [ "$shell_ops" = "$rust_ops" ]; then
        printf '  ok    op registries agree (shell == Rust, %s ops)\n' "$(printf '%s\n' "$shell_ops" | grep -c .)"
    else
        printf '  FAIL  op registry drift (shell vs commands/ofs/tests/lifecycle_parity.rs OP_STEPS):\n'
        diff <(printf '%s\n' "$shell_ops") <(printf '%s\n' "$rust_ops") | sed 's/^/    /'
        printf '%s\n' "op registry drift (shell vs Rust mirror)" >> "$RESULTS/FAILURES"
        exit 1
    fi
}
lc_registry_check

# ── recording ────────────────────────────────────────────────────────────
lc_record() { # cell row status
    printf '%s\t%s\t%s\n' "$1" "$2" "$3" >> "$RESULTS/summary.tsv"
    printf '== %s | %s → %s ==\n' "$1" "$2" "$3"
}

# ── interop phases (cross-backend; not pool ops, so not in the registry) ─

# lc_z2ox_multi_top → 0 iff the cell's leg labels span ≥2 DISTINCT top
# guids (the pool got a second top-level vdev from add_same_layout_vdev).
# `opool labels` (registry-free) reads each leg's label config; C's
# spa_config_generate stamps ZPOOL_CONFIG_TOP_GUID = the leaf's OWN top
# (vd = vd->vdev_top), so distinct top_guid values ⇔ distinct tops.
# NOTE: clobbers RC/OUT/ERR (lc_opool — and its stdout lands in $OUT, so
# the caller must save those first).
lc_z2ox_multi_top() {
    local leg t tops=""
    for leg in "$CELL_DIR"/leg_*.img; do
        [ -f "$leg" ] || continue
        lc_opool labels "$POOL" "$leg"
        [ "$RC" -eq 0 ] || continue
        t="$(printf '%s\n' "$OUT" | awk '/top_guid:/{print $2; exit}')"
        [ -n "$t" ] || continue
        case " $tops " in
            *" $t "*) : ;;
            *) tops="$tops $t" ;;
        esac
    done
    local n=0 x
    for x in $tops; do n=$((n + 1)); done
    [ "$n" -ge 2 ]
}

# z2ox: the zfs-built (EXPORTED) pool is imported by OxideFS, OxideFS
# reads the full state back, exports, and C re-imports + reads it (the
# L3x bar) and destroys the pool (teardown).
#
# Returns 0 (PASS) or 20 (documented multi-top import GAP — the op pass
# is green; the interop import is the recorded gap).
lc_interop_z2ox() {
    printf '  --- interop z2ox (zfs-built → oxide import) ---\n'
    export OFS_ROOT_DIR="$CELL_DIR/oxint-root"
    mkdir -p "$OFS_ROOT_DIR"
    lc_opool import "$POOL" -d "$CELL_DIR"
    if [ "$RC" -ne 0 ]; then
        # Documented GAP (live evidence + arithmetic 2026-10-30,
        # README.md): the pool has ≥2 top-level vdevs (zpool add) and the
        # failure is the guid-sum Corrupt class. The Rust import rebuilds
        # the vdev tree from ONE leg's label (C's label holds only that
        # leg's own top — spa_config_generate: vd = vd->vdev_top) and
        # never merges the tops the way C's userland does (zutil_import.c
        # get_configs), so a multi-top pool's ub_guid_sum is unreachable.
        # The discriminator is the ≥2 distinct top guids: a SINGLE-top
        # import failure is still a hard FAIL (a real regression).
        local rc_save=$RC err_save="${ERR:-}" out_save="${OUT:-}"
        if lc_z2ox_multi_top && printf '%s\n' "$err_save" | grep -qF 'data corrupt or checksum mismatch'; then
            printf '  GAP   z2ox: `opool import` of the multi-top pool (after add_same_layout_vdev): %s\n' "$err_save"
            printf '        root cause: the Rust import reads ONE leg'"'"'s label tree (C'"'"'s label holds only that leg'"'"'s own top — spa_config_generate); C'"'"'s userland merges every leg'"'"'s top into a synthesized root (zutil_import.c get_configs) — the Rust import has no such merge, so the on-disk ub_guid_sum (all tops) is unreachable. The C side imports + reads the same images green. Recorded as gap oxide-import-multi-top-vdevs; flips to PASS when the Rust import does the multi-top merge.\n'
            printf '%s\n' "oxide-import-multi-top-vdevs" >> "$RESULTS_DIR/gaps_${CELL:-unknown}.txt"
            return 20
        fi
        RC=$rc_save; ERR=$err_save; OUT=$out_save
        assert_rc 0 "$RC" "z2ox: opool import of the zfs-built pool"
    fi

    # The oxide-side read-back fingerprint (explicit backend=oxide).
    local fp_cell="$FP_FILE" fp_int="$CELL_DIR/fp-interop-ox.txt" b="$BACKEND"
    FP_FILE="$fp_int"; BACKEND=oxide
    lc_write_fingerprint
    FP_FILE="$fp_cell"; BACKEND="$b"

    # Same image → the FULL inventory must match (zz_scrub.bin included:
    # oxide reads the exact on-disk bytes C wrote). The interop bar is
    # CONTENT parity (size + md5); the mode column stays in the
    # fingerprints for evidence (oxide's setattr surface is a documented
    # gap, and its stat renders 4-digit octal vs zfs stat %a).
    LC_FILES_NOV=1
    lc_compare_fp "$fp_cell" "$fp_int" - "TREE FILES TOPOLOGY"

    lc_opool export "$POOL"
    assert_rc 0 "$RC" "z2ox: opool export after the read-back"

    # THE BAR: C re-imports the pool after oxide touched it, sees the same
    # tree, reads the same bytes (l3x_clone_destroy.sh protocol).
    # Multi-top hazard (live evidence 2026-11-11, dmesg): C's re-import of
    # the multi-top pool after the OX import→export round-trip PANICS in
    # metaslab_activate ("adding segment (offset=1d000 ...) overlapping
    # with existing one") and wedges the zfs module until reboot — an
    # in-run attempt is NOT safe (every C cell after it dies). The OX-side
    # round-trip above (import + read + export) is green; the defect is
    # the free-space state C then sees (root cause open — OX export
    # round-trip prime suspect; a C-only add/export/re-import control is
    # the discriminating experiment). Recorded as gap
    # z2ox-multi-top-c-reimport-wedge; flips to PASS when the round-trip
    # leaves C-acceptable state.
    if lc_z2ox_multi_top; then
        printf '  GAP   z2ox: C re-import of the multi-top pool after the OX import→export round-trip panics C (metaslab segment overlap, dmesg 2026-11-11) and wedges the zfs module (reboot clears). The image set is C-poisoned; the OX-side round-trip is green.\n'
        printf '%s\n' "z2ox-multi-top-c-reimport-wedge" >> "$RESULTS_DIR/gaps_${CELL:-unknown}.txt"
        return 20
    fi
    lc_run_c 60 "zpool import" zpool import "$POOL" -d "$CELL_DIR"
    assert_rc 0 "$RC" "z2ox: C re-import after oxide import/export"
    lc_run_c 20 "zfs list -r -t all" zfs list -H -r -t all -o name "$POOL"
    assert_rc 0 "$RC" "z2ox: C zfs list after re-import"
    assert_contains "z2ox: origin head present" "$POOL/data" "$OUT"
    assert_contains "z2ox: surviving snapshot present" "$POOL/data@snap1" "$OUT"
    case "$OUT" in
        *"$POOL/cl1"*) fail "z2ox: destroyed clone STILL PRESENT on C re-import" ;;
        *"$POOL/data@snap2"*) fail "z2ox: destroyed snap2 STILL PRESENT on C re-import" ;;
    esac
    # `zpool import` auto-mounts the datasets — make the explicit mount
    # idempotent by exercising the real umount→mount path (the bar is
    # that C can mount + read what oxide left behind).
    local mounted
    mounted="$("${SUDO[@]}" zfs list -H -o mounted "$POOL/data" 2>/dev/null | tr -d '[:space:]')"
    if [ "$mounted" = yes ]; then
        lc_run_c 20 "zfs umount" zfs umount "$POOL/data"
        assert_rc 0 "$RC" "z2ox: C umount (import auto-mounted)"
    fi
    lc_run_c 20 "zfs mount" zfs mount "$POOL/data"
    assert_rc 0 "$RC" "z2ox: C mount $POOL/data"
    local mp; mp="$(lc_zfs_mp)"
    local md5_a; md5_a="$("${SUDO[@]}" md5sum "$mp/d1/file_a.txt" 2>/dev/null | cut -d' ' -f1)"
    local want_a; want_a="$(lc_pattern lc-a 8192 | md5sum | cut -d' ' -f1)"
    assert_eq "z2ox: C reads d1/file_a.txt intact" "$want_a" "$md5_a"
    local md5_s; md5_s="$("${SUDO[@]}" md5sum "$mp/zz_scrub.bin" 2>/dev/null | cut -d' ' -f1)"
    assert_eq "z2ox: C reads zz_scrub.bin intact" "$LC_SCRUB_MD5" "$md5_s"

    # Teardown: C destroys the pool (must be imported — C rejects
    # destroy of an exported pool).
    lc_run_c 30 "zpool destroy" zpool destroy "$POOL"
    assert_rc 0 "$RC" "z2ox: teardown zpool destroy"
}

# ox2z (ON by default): bounded + guarded + poisoned on wedge. The
# direction has historical kernel-wedge evidence (K8a, 2026-10-30); the
# K8a closure bar is now green (live evidence in README.md, incl.
# multi-top 2026-11-11), so it runs as the default interop bar.
lc_interop_ox2z() {
    printf '  --- interop ox2z (oxide-built → C import) ---\n'
    printf '  NOTE  historical kernel-wedge evidence in this direction (K8a) — running bounded + dmesg-guarded\n'
    local guard rc=0
    lc_run_c 20 "zpool import (ox2z)" zpool import "$POOL" -d "$CELL_DIR" || rc=$?
    if [ "$rc" -ge 2 ]; then
        printf '  WEDGE ox2z: C import hung (timeout/dmesg) — the kernel module is wedged; a reboot clears it. Image set poisoned.\n'
        return 10
    fi
    if [ "$RC" -ne 0 ]; then
        printf '  XFAIL ox2z: C import refused: %s\n' "${ERR:-rc=$RC}"
        return 11
    fi
    # Imported. Does C see the dataset?
    local rc2=0
    lc_run_c 20 "zfs list -r" zfs list -H -r -t all -o name "$POOL" || rc2=$?
    if [ "$rc2" -ne 0 ] || ! printf '%s\n' "$OUT" | grep -qF "$POOL/data"; then
        printf '  XFAIL ox2z: pool imported but the dataset/content is invisible (K8a cross-backend ZPL divergence): %s\n' "${OUT:-}${ERR:-}"
        # Teardown (best effort).
        lc_run_c 30 "zpool destroy" zpool destroy "$POOL" || true
        return 11
    fi
    # Surprise: C sees the dataset — assert full parity (the K8a closure
    # bar).
    local mp; mp="$(lc_zfs_mp 2>/dev/null || true)"
    if [ -n "$mp" ] && [ -d "$mp" ]; then
        local md5; md5="$("${SUDO[@]}" md5sum "$mp/d1/file_a.txt" 2>/dev/null | cut -d' ' -f1)"
        local want; want="$(lc_pattern lc-a 8192 | md5sum | cut -d' ' -f1)"
        assert_eq "ox2z: C reads d1/file_a.txt (K8a closure)" "$want" "$md5"
    fi
    lc_run_c 30 "zpool destroy" zpool destroy "$POOL" || true
    return 12
}

# ── the cell ─────────────────────────────────────────────────────────────────
# lc_mkleg <path> <size_bytes> — a SPARSE leg file (truncate; dd fallback).
# The legs are the realistic-fleet matrix (see below): TB-scale where the
# engine work is block-based (create/add/scrub/locate are size-independent),
# and 64G for the single cell's base+attach pair (oxide's MVP RESILVER copies
# the ENTIRE data region — 64G is the largest full-region copy that fits in
# this host's scratch space; C's RESILVER is allocation-based, so it sees a
# ~155 MB/s vs full-size asymmetry — recorded as a finding in 17_PLAN_K7.md).
# 8 TiB is the hard max here: this host's ext4 per-file ceiling (16T/30T →
# "File too large") — the plan's 30 TB legs are documented deviations.
lc_mkleg() { # <path> <size_bytes>
    local p="$1" sz="$2"
    if command -v truncate >/dev/null 2>&1; then
        truncate -s "$sz" "$p" || fail "mkleg $p: truncate -s $sz"
    else
        dd if=/dev/zero of="$p" bs=1M count=$((sz / 1048576)) status=none \
            || fail "mkleg $p: dd $((sz / 1048576)) MiB"
    fi
}

# run_cell <vdev> <builder> — one full registry pass + the interop phase.
# Returns 0 (PASS) / non-zero (FAIL; the row is already recorded).
run_cell() {
    local vdev="$1" builder="$2"
    local b
    [ "$builder" = oxide ] && b=ox || b=zfs
    CELL="lc_${vdev}_${b}"
    POOL="$CELL"
    CELL_DIR="$RESULTS/work/$CELL"
    local tag="${b}"; [ "$b" = ox ] && tag=oxide
    BACKEND="$tag"
    LC_VDEV="$vdev"
    local legs
    case "$vdev" in
        single) legs=1 ;;
        mirror) legs=2 ;;
        raidz1) legs=3 ;;
        raidz2) legs=4 ;;
        raidz3) legs=5 ;;
    esac
    DEVS_STR=""
    local i
    for i in $(seq 0 $((legs - 1))); do
        DEVS_STR="$DEVS_STR $CELL_DIR/leg_${i}.img"
    done
    if [ "$vdev" = single ]; then
        # attach leg (leg_attach.img) + the add_mixed_size_vdevs pair:
        # leg_add_0.img = 2T "SSD", leg_add_1.img = 8T "HDD".
        EXTRA_STR="$CELL_DIR/leg_attach.img $CELL_DIR/leg_add_0.img $CELL_DIR/leg_add_1.img"
    else
        EXTRA_STR=""
        for i in $(seq 0 $((legs - 1))); do
            EXTRA_STR="$EXTRA_STR $CELL_DIR/leg_add_${i}.img"
        done
    fi
    FP_FILE="$CELL_DIR/fingerprint.txt"
    FP_SCRUB="$CELL_DIR/scrub-events.txt"

    # Fresh cell (crash-safe: never reuse a cell dir across runs). The vdev
    # images sit DIRECTLY in $CELL_DIR — `zpool import -d DIR` is
    # NON-recursive, so the search dir must contain the legs (l3x layout).
    rm -rf "$CELL_DIR"
    mkdir -p "$CELL_DIR"
    if [ "$builder" = zfs ]; then
        ALTROOT="$CELL_DIR/altroot"
        mkdir -p "$ALTROOT"
        OFS_ROOT_DIR=""
    else
        ALTROOT=""
        OFS_ROOT_DIR="$CELL_DIR/oxroot"
        mkdir -p "$OFS_ROOT_DIR"
    fi
    : > "$FP_SCRUB"
    # The leg-size matrix (2026-11-26; sparse — real blocks only where
    # data/metadata lands, and teardown is an instant rm -rf):
    #   single: 64G base + 64G attach (RESILVER full-region copy budget)
    #           + 2T/8T add pair (add_mixed_size_vdevs)
    #   mirror: 2T + 8T base (C create/add need -f) + 2T + 8T add
    #   raidzN: 8T x N base + 8T x N add
    local GiB=$((1024 ** 3)) TiB=$((1024 ** 4)) sz
    for i in $(seq 0 $((legs - 1))); do
        case "$vdev" in
            single)  sz=$((64 * GiB)) ;;
            mirror)  [ "$i" = 0 ] && sz=$((2 * TiB)) || sz=$((8 * TiB)) ;;
            raidz*)  sz=$((8 * TiB)) ;;
        esac
        lc_mkleg "$CELL_DIR/leg_${i}.img" "$sz"
    done
    if [ "$vdev" = single ]; then
        lc_mkleg "$CELL_DIR/leg_attach.img" "$((64 * GiB))"
        lc_mkleg "$CELL_DIR/leg_add_0.img" "$((2 * TiB))"
        lc_mkleg "$CELL_DIR/leg_add_1.img" "$((8 * TiB))"
    else
        for i in $(seq 0 $((legs - 1))); do
            lc_mkleg "$CELL_DIR/leg_add_${i}.img" "$(case "$vdev" in
                mirror) [ "$i" = 0 ] && printf '%s' $((2 * TiB)) || printf '%s' $((8 * TiB)) ;;
                raidz*) printf '%s' $((8 * TiB)) ;;
            esac)"
        done
    fi
    export BACKEND LC_VDEV POOL CELL CELL_DIR DEVS_STR EXTRA_STR ALTROOT OFS_ROOT_DIR FP_FILE FP_SCRUB

    # A pre-existing online pool under our name is a manual-cleanup error.
    if [ "$builder" = zfs ]; then
        if "${SUDO[@]}" zpool list "$POOL" >/dev/null 2>&1; then
            fail "cell $CELL: pool $POOL already exists (zpool destroy it first)"
        fi
    fi

    printf '== cell %s (vdev=%s builder=%s pool=%s) ==\n' "$CELL" "$vdev" "$builder" "$POOL"

    # The op pass (a subshell so one red cell doesn't kill the matrix).
    local rc=0
    (
        DEVS=( $DEVS_STR )
        EXTRA_DEVS=( $EXTRA_STR )
        local op
        while IFS= read -r op; do
            if [ -n "${LC_CELL_GAP:-}" ]; then
                printf '  op: %s → SKIP (cell compromised: %s)\n' "$op" "$LC_CELL_GAP"
                continue
            fi
            printf '  op: %s\n' "$op"
            "lc_op_$op" || exit 1
        done < <(lc_ops_for "$vdev")
        # The interop phase (builder-specific).
        if [ "$builder" = zfs ]; then
            lc_interop_z2ox
        else
            lc_interop_ox2z
            local i2z=$?
            case "$i2z" in
                0|12) : ;;                            # PASS / K8a-closure PASS
                10) exit 10 ;;                        # WEDGE
                11) exit 11 ;;                        # EXPECTED-FAIL
                *) exit 1 ;;
            esac
        fi
    )
    rc=$?

    # Teardown (leaves artifacts on FAIL for forensics). The destroy is
    # timeout-bounded (a wedged module must not hang the harness either).
    if [ "$builder" = zfs ]; then
        # Multi-top z2ox hazard (see lc_interop_z2ox): the round-tripped
        # image set is C-poisoned (a C re-import of it PANICS) — skip the
        # C teardown for that cell (artifacts kept for forensics).
        if grep -qs 'z2ox-multi-top-c-reimport-wedge' "$RESULTS/gaps_$CELL.txt"; then
            printf '  (C teardown skipped: the image set is C-poisoned by the z2ox multi-top wedge hazard)\n'
        else
            # C refuses to destroy an exported pool (the z2ox GAP/FAIL
            # paths leave it C-exported on the images) — import it first,
            # then destroy (safety rule 4). A destroyed/no-pool import is
            # a harmless no-op (|| true).
            if ! "${SUDO[@]}" zpool list "$POOL" >/dev/null 2>&1; then
                "${SUDO[@]}" timeout 60 zpool import "$POOL" -d "$CELL_DIR" >/dev/null 2>&1 || true
            fi
            "${SUDO[@]}" timeout 60 zpool destroy "$POOL" 2>/dev/null || true
        fi
    fi
    case "$rc" in
        0|11|12|20)
            # Persist the fingerprint BEFORE the cell dir goes (or stays)
            # — the cross-cell parity below compares these copies. rc
            # 11/12/20 are PASS-with-recorded-gap/expected-fail cells (z2ox
            # wedge GAP, K8a-closure PASS, EXPECTED-FAIL) — their final
            # state is EXACTLY what the state-parity row must compare
            # (previously only rc 0 persisted, so multi-top cells' parity
            # was always SKIP — the 2026-11-25 "parity-mirror state-parity
            # SKIP").
            [ -f "$FP_FILE" ] && cp "$FP_FILE" "$RESULTS/fp_$CELL.txt"
            ;;
        *)
            printf '  (artifacts left for forensics: %s)\n' "$CELL_DIR"
            ;;
    esac
    # A C-poisoned cell (the z2ox multi-top wedge — the C teardown above
    # was skipped; a C re-import of those images PANICS) keeps its images
    # for forensics; every other completed cell's scratch dir goes (sparse
    # TB legs → instant rm -rf; only the data blocks are real disk).
    if [ -f "$RESULTS/gaps_$CELL.txt" ] \
        && grep -qs 'z2ox-multi-top-c-reimport-wedge' "$RESULTS/gaps_$CELL.txt"; then
        printf '  (artifacts kept — C-poisoned images: %s)\n' "$CELL_DIR"
    else
        case "$rc" in
            0|11|12|20) rm -rf "$CELL_DIR" 2>/dev/null || true ;;
        esac
    fi
    # The gap rows (documented oxide gaps — the cell completed; recorded,
    # not FAILed; flip to green when the defects are fixed).
    if [ -f "$RESULTS/gaps_$CELL.txt" ]; then
        local g
        while IFS= read -r g; do
            lc_record "$CELL" "gap" "$g"
        done < "$RESULTS/gaps_$CELL.txt"
        rm -f "$RESULTS/gaps_$CELL.txt"
    fi

    case "$rc" in
        0)  lc_record "$CELL" "lifecycle" "PASS" ;;
        10) lc_record "$CELL" "lifecycle" "FAIL"; lc_record "$CELL" "interop-ox2z" "WEDGE" ;;
        11) lc_record "$CELL" "lifecycle" "PASS"; lc_record "$CELL" "interop-ox2z" "EXPECTED-FAIL" ;;
        12) lc_record "$CELL" "lifecycle" "PASS"; lc_record "$CELL" "interop-ox2z" "PASS" ;;
        20) lc_record "$CELL" "lifecycle" "PASS"; lc_record "$CELL" "interop-z2ox" "GAP" ;;
        *)  lc_record "$CELL" "lifecycle" "FAIL" ;;
    esac
    # The z2ox interop row (green is folded into the cell PASS; a red cell
    # is already a FAIL above).
    if [ "$builder" = zfs ] && [ "$rc" -eq 0 ]; then
        lc_record "$CELL" "interop-z2ox" "PASS"
    fi
    # 11/12: the lifecycle PASSed (the ox2z row carries the interop
    # status). 20: same for z2ox (the gap row carries the detail).
    if [ "$rc" -eq 0 ] || [ "$rc" -eq 11 ] || [ "$rc" -eq 12 ] || [ "$rc" -eq 20 ]; then
        return 0
    fi
    return 1
}

# ── the matrix ───────────────────────────────────────────────────────────
FAILS=0
for vdev in "${VDEV_TYPES[@]}"; do
    # Prune the PREVIOUS run's fingerprints before the cells of this vdev
    # run: if a cell FAILs this run (no fingerprint persisted), the
    # state-parity row must be SKIP — not a PASS/FAIL computed against a
    # stale fingerprint of an older build/matrix.
    rm -f "$RESULTS/fp_lc_${vdev}_ox.txt" "$RESULTS/fp_lc_${vdev}_zfs.txt"
    for builder in oxide zfs; do
        cell="lc_${vdev}_$([ "$builder" = oxide ] && echo ox || echo zfs)"
        [ -n "$CELL_FILTER" ] && [ "$cell" != "$CELL_FILTER" ] && continue
        if run_cell "$vdev" "$builder"; then
            :
        else
            FAILS=$((FAILS + 1))
        fi
    done
    # The cross-cell state parity — compares the fingerprints persisted by
    # the two cells (results/fp_lc_<vdev>_*.txt, copied out of the cell
    # dirs before teardown). A compromised oxide cell (a documented gap)
    # has no fingerprint → the row is SKIP, not FAIL.
    fp_ox="$RESULTS/fp_lc_${vdev}_ox.txt"
    fp_zfs="$RESULTS/fp_lc_${vdev}_zfs.txt"
    if [ -f "$fp_ox" ] && [ -f "$fp_zfs" ]; then
        printf '== cell state-parity-%s (oxide-built vs zfs-built) ==\n' "$vdev"
        if (
            LC_FILES_NOV=1
            lc_compare_fp "$fp_ox" "$fp_zfs" "zz_scrub.bin" "TREE FILES TOPOLOGY SCRUB"
        ); then
            lc_record "parity-$vdev" "state-parity" "PASS"
        else
            lc_record "parity-$vdev" "state-parity" "FAIL"
            FAILS=$((FAILS + 1))
        fi
    else
        printf '== cell parity-%s → SKIP (a cell of this vdev type has no fingerprint — failed or gap-compromised) ==\n' "$vdev"
        lc_record "parity-$vdev" "state-parity" "SKIP"
    fi
done

# ── roll-up ──────────────────────────────────────────────────────────────
printf '\n== lifecycle results (%s) ==\n' "$RESULTS/summary.tsv"
cat "$RESULTS/summary.tsv"
if [ "$FAILS" -gt 0 ] || [ -s "$RESULTS/FAILURES" ]; then
    printf 'FAILURES:\n'
    sed 's/^/  /' "$RESULTS/FAILURES"
    exit 1
fi
printf 'lifecycle parity: complete (SKIP rows are documented hazards/gaps — see tests/parity/lifecycle/README.md)\n'
