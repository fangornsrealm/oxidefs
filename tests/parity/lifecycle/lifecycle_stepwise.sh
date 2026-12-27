#!/usr/bin/env bash
# lifecycle_stepwise.sh — step-by-step BINARY parity (see README.md).
#
# The normal lifecycle suite compares the NORMALIZED state (tree / files /
# topology / scrub events) at the END of the pass. This driver instead runs
# the same op registry in BOTH cells (oxide + zfs) STEP BY STEP and, after
# every step, compares the RAW VDEV IMAGE BYTES of the two pools
# (per-4 KiB-block manifests, lc_bin.py):
#
#   step N:  oxide cell runs op N → zfs cell runs op N → compare leg bytes
#
# The leg region map is VDEV_OFFSET_IS_LABEL (zfs-2.4.4 vdev_impl.h, the
# same constants oxide stamps — vdev/label.rs):
#   [0, 4 MiB) ∪ [size-512 KiB, size)  → LABEL/UB region: expected-variable
#     (pool name, guids, wall-clock times, pool state, uberblock ring) —
#     two independent pools ALWAYS differ here; not a divergence.
#   everything in between             → DATA region: actual on-disk state.
#     With the SHARED scrub payload (LC_SCRUB_REF — the same 4 MiB urandom
#     in both cells) any data-region difference is a real on-disk
#     divergence: block placement, content, checksum, txg, or any other
#     metadata word. The first such step = THE divergent operation.
#
#     EXCEPTION — the §1.1 mask class (BINARY_PARITY_PLAN.md, lc_mask.py):
#     the words C itself draws from RNG or wall clock (ZAP salts, dataset
#     guid/fsid, creation times, txg/time-stamped pool-dir entries, and
#     the dnode block checksums over them) are EXPECTED to vary between
#     two independent pools. lc_mask.py decodes each differing block
#     slot-by-slot under the 512 B slot model (dnode / micro-ZAP / free
#     slots; a 16 K ZAP fat/leaf object spanning the block classifies it
#     as `leaf`). A data block differing ONLY in those masked words is
#     STATUS MASKED-IDENTICAL (weight 2 — not a divergence; the stop
#     condition is still a genuine DATA-DIFF, weight 3).
#
# Wall-clock caveat: every file dnode SA carries atime/mtime/ctime set at
# write time, so dnode blocks can legitimately differ by a HANDFUL of
# words (time fields + the block checksum). The per-block DEEP dump
# (8-byte words, hex + decimal) lets the analyst separate those from real
# divergences (placement, txg, content, ...). lc_step_note() flags the
# steps where this is expected.
#
# Cross-import mode (--mode=ximport|both, --dangerous-ximport): after each
# step, a COPY of the oxide cell's image set is imported by OpenZFS
# (bounded + dmesg-guarded, lc_run_c protocol), C's tree/state is
# recorded, the pool is exported, and the image bytes are compared
# BEFORE vs AFTER the import. A C import/export that only rewrites the
# label region means the step-N oxide pool is fully C-compatible; any
# DATA-region rewrite (or a refused import) means OpenZFS itself had to
# normalize/correct the oxide state at that step — step N is the
# divergence boundary. THIS DIRECTION HAS LIVE KERNEL-WEDGE / PANIC
# HISTORY (README.md, ox2z section) — it is OFF unless
# --dangerous-ximport is passed, and a WEDGE poisons the pass (a reboot
# is the recovery).
#
# Usage:
#   lifecycle_stepwise.sh [--vdev=single|mirror|raidz1|raidz2|raidz3]
#                         [--mode=compare|ximport|both]
#                         [--dangerous-ximport] [--keep-all]
#
# Artifacts (tests/parity/lifecycle/results/stepwise/<vdev>/):
#   step_results.tsv          per step: op, per-cell rc, compare status
#   ximport_results.tsv       per step: C import verdict + byte delta
#   cell_sw_<vdev>_{ox,zfs}/  the two live cells (teared down: zfs pool
#                             destroyed, oxide root rm -rf'd)
#   steps/NN_<op>/            per-step leg snapshots (ox/ + zf/) +
#                             manifests + report_<leg>.txt DEEP diffs.
#                             Kept up to and including the FIRST
#                             data-region divergence step (+1); use
#                             --keep-all to retain every step.
#   op_NN_<op>_<backend>.log  the op's stdout/stderr per cell (forensics)
#
# Exit: 0 = pass completed (a divergence, if any, is REPORTED, not a
#       harness failure — this is a locating tool); 1 = harness error.
set -u

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../../.." && pwd)"
RESULTS="$HERE/results"
BIN="$ROOT/target/debug"
LCBIN="$HERE/lc_bin.py"

PYTHON="$(command -v python3 || true)"
[ -n "$PYTHON" ] || { printf 'python3 is required (lc_bin.py)\n' >&2; exit 2; }
[ -f "$LCBIN" ] || { printf 'lc_bin.py missing\n' >&2; exit 2; }
[ -x "$BIN/ofs" ] && [ -x "$BIN/opool" ] || {
    printf 'build the CLIs first: cargo build -p ofs -p opool\n' >&2; exit 1; }

# ── arguments ────────────────────────────────────────────────────────────
VDEV_FILTER="single"
MODE="compare"                 # compare | ximport | both
DANGEROUS_XIMPORT=0
KEEP_ALL=0
while [ $# -gt 0 ]; do
    case "$1" in
        --vdev=*)              VDEV_FILTER="${1#--vdev=}" ;;
        --mode=*)              MODE="${1#--mode=}" ;;
        --dangerous-ximport)   DANGEROUS_XIMPORT=1 ;;
        --keep-all)            KEEP_ALL=1 ;;
        *) printf 'unknown argument: %s\n' "$1" >&2; exit 2 ;;
    esac
    shift
done
case "$VDEV_FILTER" in
    single|mirror|raidz1|raidz2|raidz3) VDEV="$VDEV_FILTER" ;;
    *) printf 'VDEV must be single|mirror|raidz1|raidz2|raidz3\n' >&2; exit 2 ;;
esac
case "$MODE" in
    compare|ximport|both) : ;;
    *) printf 'MODE must be compare|ximport|both\n' >&2; exit 2 ;;
esac
if [ "$MODE" != compare ] && [ "$DANGEROUS_XIMPORT" != 1 ]; then
    printf 'mode %s cross-imports oxide-built pool images into the C kernel —\n' "$MODE" >&2
    printf 'documented kernel-wedge / spl_panic hazard (README.md, ox2z section).\n' >&2
    printf 'Re-run with --dangerous-ximport to accept that risk.\n' >&2
    exit 2
fi

# ── root (the zfs backend) ───────────────────────────────────────────────
if [ "$(id -u)" -eq 0 ]; then
    SUDO_CMD=""
else
    # sudo or doas, whichever is on this host (FreeBSD base ships doas).
    SUDO_BIN="$(command -v sudo 2>/dev/null || command -v doas 2>/dev/null || true)"
    [ -n "$SUDO_BIN" ] || { printf 'root required for the zfs backend (no sudo/doas)\n' >&2; exit 1; }
    SUDO_CMD="$SUDO_BIN"
    # Bare `sudo ...` in a subscript resolves via the doas shim.
    if [ -z "$(command -v sudo 2>/dev/null)" ] && [ -n "$(command -v doas 2>/dev/null)" ]; then
        _shim="${TMPDIR:-/tmp}/oxlc-sudoshim-$$"
        mkdir -p "$_shim"
        printf '#!/bin/sh\nexec doas "$@"\n' > "$_shim/sudo"
        chmod +x "$_shim/sudo"
        PATH="$_shim:$PATH"
        export PATH
    fi
fi

# ── the pass workspace ───────────────────────────────────────────────────
SWDIR="$RESULTS/stepwise/$VDEV"
rm -rf "$SWDIR"
mkdir -p "$SWDIR"
: > "$SWDIR/step_results.tsv"
: > "$SWDIR/ximport_results.tsv"

# SHARED scrub payload: both cells get the SAME urandom bytes (the stepwise
# bar is byte parity — a per-cell random payload would show up as a
# data-region difference at create_files, which is content, not divergence).
head -c 4M /dev/urandom > "$SWDIR/zz_scrub_shared.bin"
LC_SCRUB_REF="$SWDIR/zz_scrub_shared.bin"
export LC_SCRUB_REF

. "$HERE/lifecycle_lib.sh"
. "$HERE/lifecycle_ops.sh"
# The lib's SUDO array is derived at source-time (before SUDO_CMD was set)
# — re-derive (bash arrays do not update retroactively).
SUDO=( ${SUDO_CMD:-} )
# Driver-scope scratch for lc_run_c (the op subshells override WORK from
# their env file).
WORK="$SWDIR/scratch"
mkdir -p "$WORK"

case "$VDEV" in
    single) NLEG=1  NEXTRA=1 ;;
    mirror) NLEG=2  NEXTRA=2 ;;
    raidz1) NLEG=3  NEXTRA=3 ;;
    raidz2) NLEG=4  NEXTRA=4 ;;
    raidz3) NLEG=5  NEXTRA=5 ;;
esac

# ── cell setup (mirrors run_cell in lifecycle_run.sh) ────────────────────
setup_cell() { # <builder> <envfile>
    local builder="$1" envf="$2" i
    local b CELL POOL CELL_DIR
    case "$builder" in
        oxide) b=ox ;;
        zfs)   b=zfs ;;
    esac
    CELL="sw_${VDEV}_${b}"
    POOL="$CELL"
    CELL_DIR="$SWDIR/cell_$CELL"
    rm -rf "$CELL_DIR"
    mkdir -p "$CELL_DIR"
    local DEVS_STR="" EXTRA_STR=""
    for i in $(seq 0 $((NLEG - 1))); do
        DEVS_STR="$DEVS_STR $CELL_DIR/leg_${i}.img"
    done
    if [ "$VDEV" = single ]; then
        EXTRA_STR="$CELL_DIR/leg_attach.img"
    else
        for i in $(seq 0 $((NEXTRA - 1))); do
            EXTRA_STR="$EXTRA_STR $CELL_DIR/leg_add_${i}.img"
        done
    fi
    local WORK="$CELL_DIR/work" FP_FILE="$CELL_DIR/fingerprint.txt"
    local FP_SCRUB="$CELL_DIR/scrub-events.txt" ALTROOT="" OFS_ROOT_DIR=""
    mkdir -p "$WORK"
    if [ "$builder" = zfs ]; then
        ALTROOT="$CELL_DIR/altroot"; mkdir -p "$ALTROOT"
    else
        OFS_ROOT_DIR="$CELL_DIR/oxroot"; mkdir -p "$OFS_ROOT_DIR"
    fi
    : > "$FP_SCRUB"
    for f in $DEVS_STR $EXTRA_STR; do
        dd if=/dev/zero of="$f" bs=1M count=128 status=none
    done
    if [ "$builder" = zfs ]; then
        if "${SUDO[@]}" zpool list "$POOL" >/dev/null 2>&1; then
            printf 'FATAL: zpool %s already exists (zpool destroy it first)\n' "$POOL" >&2
            exit 1
        fi
    fi
    {
        printf 'export BACKEND=%s\n' "$builder"
        printf 'export LC_VDEV=%s\n' "$VDEV"
        printf 'export POOL=%s\n' "$POOL"
        printf 'export CELL=%s\n' "$CELL"
        printf 'export CELL_DIR=%s\n' "$CELL_DIR"
        printf 'DEVS=(%s)\n' "$DEVS_STR"
        printf 'EXTRA_DEVS=(%s)\n' "$EXTRA_STR"
        printf 'export DEVS_STR="%s"\n' "$DEVS_STR"
        printf 'export EXTRA_STR="%s"\n' "$EXTRA_STR"
        printf 'export WORK=%s\n' "$WORK"
        printf 'export FP_FILE=%s\n' "$FP_FILE"
        printf 'export FP_SCRUB=%s\n' "$FP_SCRUB"
        printf 'export ALTROOT=%s\n' "$ALTROOT"
        printf 'export OFS_ROOT_DIR=%s\n' "$OFS_ROOT_DIR"
        printf 'export LC_SCRUB_REF=%s\n' "$LC_SCRUB_REF"
    } > "$envf"
}

ENV_OX="$SWDIR/env_ox"
ENV_ZF="$SWDIR/env_zfs"
setup_cell oxide "$ENV_OX"
setup_cell zfs   "$ENV_ZF"
OXPOOL="$(sed -n 's/^export POOL=//p' "$ENV_OX")"

# The cell's leg files (both cells have the same layout).
leg_paths() { # <envfile>
    ( . "$1"; printf '%s\n' "${DEVS[@]}" "${EXTRA_DEVS[@]}" )
}

# Run one op for one cell in an isolated subshell (fail() exits the
# subshell, not the driver). stdout+stderr → the per-cell op log.
run_op_cell() { # <envfile> <op> <log>
    ( . "$1"; "lc_op_$2" ) > "$3" 2>&1
}

# Expected-variable notes for the known per-run differences (wall-clock
# times, the intentional corruption).
lc_step_note() { # <op>
    case "$1" in
        change_permissions)
            printf 'NOTE wall-clock: both cells chmod d1/file_a.txt to 640 — the dnode SA ctime word (real time on each cell) + the block checksum differ by CONSTRUCTION; the mode word must agree; words beyond those are a divergence\n' ;;
        change_timestamps)
            printf 'NOTE wall-clock: both cells set d1/file_a.txt atime+mtime to 2020-01-01Z — the dnode SA ctime word (real time on each cell) + the block checksum differ by CONSTRUCTION; the atime/mtime words must agree; words beyond those are a divergence\n' ;;
        corrupt_leg)
            printf 'NOTE intentional corruption (both cells, per-cell urandom damage): the corrupted scrub block(s) differ by CONSTRUCTION — not a divergence. The scrub_rebuild step is where both pools must converge back to the shared payload bytes\n' ;;
        create_files|rename_file|rename_dir|remove_file|remove_dir|snapshot_s1|clone|snapshot_s2|destroy_clone|destroy_snapshot_s2)
            printf 'NOTE wall-clock: every touched file dnode SA carries atime/mtime/ctime from real time — a HANDFUL of differing words (time fields + the block checksum) on dnode blocks is EXPECTED; words beyond those (txg, size, content, placement) are a divergence\n' ;;
        hold_release|recursive_snapshot|defer_destroy|promote|send_recv_full|send_recv_incremental|send_recv_raw|send_recv_resume|send_recv_force)
            printf 'NOTE K5/K6 shared op: the op creates + destroys its own scratch datasets on $POOL — every dnode/SA touch carries real-time atime/mtime/ctime, so a HANDFUL of differing words (time fields + block checksums) on dnode/metaslab blocks is EXPECTED by CONSTRUCTION; the scratch is gone before `fingerprint`, so the surviving tree (data + data@snap1) is what must match — words beyond the time/checksum fields (txg, size, content, placement) are a divergence\n' ;;
        scrub_after_attach)
            printf 'NOTE clean scrub: the freshly attached mirror has NO corruption — both pools must settle the attach and report a clean scan (zfs: "repaired 0B"; oxide: 1 ONLINE mirror); the attach+resilver write paths are the divergence candidates here, so any DATA-DIFF is a real divergence\n' ;;
    esac
}

# ── the per-step binary compare ──────────────────────────────────────────
# lc_compare_step <n> <op> <stepdir> → 0 identical, 1 label-only,
# 2 masked-identical, 3 data-diff.
# Compares every leg file of the two cells (base legs + the attach/add leg;
# before attach/add both are zero → identical), writes the per-leg reports
# + manifests into <stepdir>.
lc_compare_step() { # <n> <op> <stepdir>
    local n="$1" op="$2" stepdir="$3"
    local leg oxleg zfleg base report status l
    local worst=0    # 0 identical, 1 label-only, 2 masked-identical, 3 data-diff
    local tot_label=0 tot_data=0
    local legs zflegs
    legs="$(leg_paths "$ENV_OX")"
    zflegs="$(leg_paths "$ENV_ZF")"
    for oxleg in $legs; do
        base="$(basename "$oxleg")"
        zfleg=""
        for l in $zflegs; do
            [ "$(basename "$l")" = "$base" ] && zfleg="$l"
        done
        [ -n "$zfleg" ] || { printf '  (no zfs leg for %s — skipped)\n' "$base"; continue; }
        report="$stepdir/report_$base.txt"
        # Manifests of the LIVE legs (captured before the next op mutates).
        "$PYTHON" "$LCBIN" manifest "$oxleg" > "$stepdir/man_ox_$base"
        "$PYTHON" "$LCBIN" manifest "$zfleg" > "$stepdir/man_zf_$base"
        size="$(stat -c %s "$oxleg")"
        "$PYTHON" "$LCBIN" diff --leg "$base" --size "$size" \
            --a "$stepdir/man_ox_$base" --b "$stepdir/man_zf_$base" \
            --fa "$oxleg" --fb "$zfleg" > "$report" 2>&1
        status="$(sed -n 's/^STATUS //p' "$report" | head -1)"
        status="${status%% *}"   # single-token contract (e.g. `LABEL-ONLY (...)` → LABEL-ONLY)
        lblocks="$(sed -n 's/.*label=\([0-9]*\).*/\1/p' "$report" | head -1)"
        dblocks="$(sed -n 's/.*data=\([0-9]*\).*/\1/p' "$report" | head -1)"
        lblocks="${lblocks:-0}"; dblocks="${dblocks:-0}"
        tot_label=$((tot_label + lblocks)); tot_data=$((tot_data + dblocks))
        printf '  leg %-14s STATUS=%-10s label_blocks=%s data_blocks=%s\n' \
            "$base" "$status" "$lblocks" "$dblocks"
        case "$status" in
            DATA-DIFF)        worst=3 ;;
            MASKED-IDENTICAL) [ "$worst" -lt 2 ] && worst=2 ;;
            LABEL-ONLY)       [ "$worst" -lt 1 ] && worst=1 ;;
        esac
    done
    local note
    note="$(lc_step_note "$op")"
    if [ -n "$note" ]; then printf '%s\n' "$note"; fi
    printf '  STEP %s (%s): worst=%s label=%s data=%s\n' "$n" "$op" "$worst" "$tot_label" "$tot_data"
    return "$worst"
}

# ── the step loop ────────────────────────────────────────────────────────
STEPS=()
while IFS= read -r l; do STEPS+=("$l"); done < <(lc_ops_for "$VDEV")

FIRST_DATA_DIFF=""
XIMPORT_RUN=0

if [ "$MODE" != ximport ]; then
    printf '== stepwise binary parity: vdev=%s mode=%s steps=%s ==\n' \
        "$VDEV" "$MODE" "${#STEPS[@]}"
    printf '   pool ox=%s zfs=%s (legs: %s base + extras)\n' \
        "$OXPOOL" "$(sed -n 's/^export POOL=//p' "$ENV_ZF")" "$NLEG"
    for si in "${!STEPS[@]}"; do
        op="${STEPS[$si]}"
        n=$((si + 1))
        stepdir="$SWDIR/steps/$(printf %02d "$n")_$op"
        mkdir -p "$stepdir"
        # Keep policy: retain full leg snapshots up to and including the
        # FIRST data-diff step (then stop, unless --keep-all).
        keep=0
        { [ -z "$FIRST_DATA_DIFF" ] || [ "$KEEP_ALL" = 1 ]; } && keep=1
        printf '\n=== step %2d: %s ===\n' "$n" "$op"
        printf '  op: oxide (cell %s)\n' "sw_${VDEV}_ox"
        run_op_cell "$ENV_OX" "$op" "$SWDIR/op_$(printf %02d "$n")_${op}_oxide.log"
        rc_ox=$?
        printf '  op: zfs   (cell %s)\n' "sw_${VDEV}_zfs"
        run_op_cell "$ENV_ZF" "$op" "$SWDIR/op_$(printf %02d "$n")_${op}_zfs.log"
        rc_zf=$?
        printf '  rc: oxide=%s zfs=%s\n' "$rc_ox" "$rc_zf"
        # Snapshot the legs NOW (before the next op mutates them).
        if [ "$keep" = 1 ]; then
            mkdir -p "$stepdir/ox" "$stepdir/zf"
            for f in $(leg_paths "$ENV_OX"); do cp -f "$f" "$stepdir/ox/$(basename "$f")"; done
            for f in $(leg_paths "$ENV_ZF"); do cp -f "$f" "$stepdir/zf/$(basename "$f")"; done
        fi
        lc_compare_step "$n" "$op" "$stepdir"
        cstat=$?
        if [ "$cstat" -eq 3 ] && [ -z "$FIRST_DATA_DIFF" ]; then
            FIRST_DATA_DIFF="$op"
            printf '\n  *** FIRST DATA-REGION DIVERGENCE: op=%s (step %s) ***\n' "$op" "$n"
            printf '  *** the leg reports + manifests for this step are retained in %s ***\n' "$stepdir"
            printf '  *** hex-diff the DATA blocks in report_*.txt to classify the divergence ***\n'
        fi
        status_word=IDENTICAL
        [ "$cstat" -eq 1 ] && status_word=LABEL-ONLY
        [ "$cstat" -eq 2 ] && status_word=MASKED-IDENTICAL
        [ "$cstat" -eq 3 ] && status_word=DATA-DIFF
        printf '%s\t%s\t%s\t%s\t%s\t%s\n' \
            "$n" "$op" "$rc_ox" "$rc_zf" "$status_word" "$FIRST_DATA_DIFF" \
            >> "$SWDIR/step_results.tsv"
    done
fi

# ── the cross-import pass (C oracle on the oxide step snapshots) ─────────
ximport_pass() {
    XIMPORT_RUN=1
    printf '\n== ximport pass (oxide step snapshots → C import, bounded) ==\n'
    printf '  HAZARD: this direction has live kernel-wedge / spl_panic history\n'
    printf '  (README.md, ox2z section). A WEDGE below poisons the pass and\n'
    printf '  a REBOOT is the recovery. Proceeding (--dangerous-ximport).\n'
    local XROOT="$SWDIR/ximport-root"
    mkdir -p "$XROOT"
    local stepdir opname xdir before after leg base
    local n=0
    local first_reject="" first_wedge="" first_data_rewrite=""
    for stepdir in "$SWDIR"/steps/*/; do
        [ -d "$stepdir/ox" ] || continue
        opname="$(basename "$stepdir")"
        opname="$(printf '%s' "$opname" | sed -E 's/^[0-9]+_//')"
        n=$((n + 1))
        xdir="$XROOT/step_$n"
        mkdir -p "$xdir"
        for f in "$stepdir"/ox/*; do cp -f "$f" "$xdir/"; done
        printf '\n=== ximport %2d: %s ===\n' "$n" "$opname"

        # Precondition: the pool name is free (exported from the previous
        # step or never imported).
        if "${SUDO[@]}" zpool list "$OXPOOL" >/dev/null 2>&1; then
            "${SUDO[@]}" timeout 30 zpool export "$OXPOOL" >/dev/null 2>&1 || true
            if "${SUDO[@]}" zpool list "$OXPOOL" >/dev/null 2>&1; then
                printf '  FAIL  pool %s still online after export attempt — aborting the pass\n' "$OXPOOL"
                printf '%s\t%s\t%s\n' "$n" "$opname" "ABORT-still-online" >> "$SWDIR/ximport_results.tsv"
                return 1
            fi
        fi

        # THE ORACLE: C imports the step-N oxide image set.
        lc_run_c 60 "zpool import (ximport $opname)" \
            zpool import "$OXPOOL" -d "$xdir" -o altroot="$XROOT/alt"
        local xrc=$?
        if [ "$xrc" -ge 2 ]; then
            printf '  *** WEDGE/ABORT at step %s (%s): C import %s — kernel may be\n' "$opname" "$n" "wedged (rc=$xrc)"
            printf '  *** D-STATE IS UNKILLABLE: check `zpool list` / dmesg; if the\n'
            printf '  *** machine is hung, REBOOT. Image set poisoned; pass stopped.\n'
            printf '%s\t%s\t%s\n' "$n" "$opname" "WEDGE" >> "$SWDIR/ximport_results.tsv"
            first_wedge="$opname"
            return 1
        fi
        if [ "$RC" -ne 0 ]; then
            printf '  C REFUSED the import at step %s (%s) — DIVERGENCE BOUNDARY:\n' "$opname" "$n"
            printf '  the last C-importable step is %s. C says:\n%s\n' "$((n - 1))" "${ERR:-rc=$RC}"
            printf '%s\t%s\t%s\t%s\n' "$n" "$opname" "REJECTED" "${ERR:-rc=$RC}" >> "$SWDIR/ximport_results.tsv"
            first_reject="$opname"
            return 0
        fi
        printf '  C import OK\n'
        lc_run_c 20 "zpool status -v (ximport $opname)" zpool status -v "$OXPOOL"
        printf '%s\n' "${OUT:-}" | sed 's/^/    | /' > "$xdir/c_status.txt"
        printf '%s\n' "${ERR:-}" | sed 's/^/    | /' >> "$xdir/c_status.txt"
        lc_run_c 20 "zfs list (ximport $opname)" \
            zfs list -H -r -t all -o name,type,origin "$OXPOOL"
        printf '%s\n' "${OUT:-}" | sed 's/^/    | /' > "$xdir/c_tree.txt"
        printf '%s\n' "${ERR:-}" | sed 's/^/    | /' >> "$xdir/c_tree.txt"
        # Export (auto-unmounts the altroot datasets), then measure what C
        # rewrote on the images: the label region is expected (state / time /
        # ub ring); a DATA-region rewrite is OpenZFS normalizing oxide state
        # (e.g. space-map condense) — that step is the divergence evidence.
        lc_run_c 30 "zpool export (ximport $opname)" zpool export "$OXPOOL"
        if [ "$RC" -ne 0 ]; then
            printf '  export failed (rc=%s %s) — continuing to the delta (best effort)\n' "$RC" "${ERR:-}"
        fi
        # before = the step manifest from the compare pass (same bytes),
        # after = the post-C-touch images.
        local verdict="C-IMPORT-OK"
        for leg in "$xdir"/*.img; do
            base="$(basename "$leg")"
            before="$stepdir/man_ox_$base"
            [ -f "$before" ] || "$PYTHON" "$LCBIN" manifest "$leg" > "$before"
            after="$xdir/man_after_$base"
            "$PYTHON" "$LCBIN" manifest "$leg" > "$after"
            size="$(stat -c %s "$leg")"
            "$PYTHON" "$LCBIN" diff --leg "x_$base" --size "$size" \
                --a "$before" --b "$after" --fa "$leg" --fb "$leg" \
                > "$xdir/xreport_$base.txt" 2>&1
            local s
            s="$(sed -n 's/^STATUS //p' "$xdir/xreport_$base.txt" | head -1)"
            s="${s%% *}"   # single-token contract (as above)
            case "$s" in
                IDENTICAL) printf '    leg %s: C rewrote NOTHING (bit-stable)\n' "$base" ;;
                LABEL-ONLY) printf '    leg %s: C rewrote label/ub region only (expected: state/time/ub)\n' "$base" ;;
                MASKED-IDENTICAL)
                    printf '    leg %s: C rewrote §1.1 mask-class words only (salt/guid/time/txg + their checksums) — benign, not a data divergence\n' "$base"
                    ;;
                DATA-DIFF)
                    printf '    leg %s: C REWROTE DATA-REGION BLOCKS — oxide state diverged from C at/before %s:\n' "$base" "$opname"
                    sed -n '/^DATA /p;/  DEEP/p;/    +0x/p' "$xdir/xreport_$base.txt" | head -40 | sed 's/^/      /'
                    [ -z "$first_data_rewrite" ] && first_data_rewrite="$opname"
                    ;;
            esac
        done
        printf '%s\t%s\t%s\n' "$n" "$opname" "$verdict" >> "$SWDIR/ximport_results.tsv"
    done
    printf '\n== ximport pass summary ==\n'
    [ -n "$first_wedge" ] && printf '   WEDGE boundary:            %s (reboot if the machine is hung)\n' "$first_wedge"
    [ -n "$first_reject" ] && printf '   first REJECTED import:     %s → the last C-valid step is the previous one\n' "$first_reject"
    [ -n "$first_data_rewrite" ] && printf '   first C data rewrite:      %s → OpenZFS normalized oxide state here\n' "$first_data_rewrite"
    [ -z "$first_wedge" ] && [ -z "$first_reject" ] && [ -z "$first_data_rewrite" ] && \
        printf '   all imported steps: C rewrote label region or §1.1 mask-class words only — the oxide image sets are C-compatible at every retained step\n'
    return 0
}

# ── teardown (after the compare pass; BEFORE the ximport pass needs none) ─
teardown_cells() {
    printf '\n== teardown ==\n'
    local zp
    zp="$(sed -n 's/^export POOL=//p' "$ENV_ZF")"
    if "${SUDO[@]}" zpool list "$zp" >/dev/null 2>&1; then
        "${SUDO[@]}" timeout 60 zpool destroy "$zp" >/dev/null 2>&1 \
            && printf '  zfs cell pool %s destroyed\n' "$zp" \
            || printf '  zfs cell pool %s: destroy failed (left imported/online)\n' "$zp"
    else
        "${SUDO[@]}" timeout 60 zpool import "$zp" -d "$(sed -n 's/^export CELL_DIR=//p' "$ENV_ZF")" >/dev/null 2>&1 || true
        "${SUDO[@]}" timeout 60 zpool destroy "$zp" >/dev/null 2>&1 \
            && printf '  zfs cell pool %s imported+destroyed\n' "$zp" \
            || printf '  zfs cell pool %s: not present (already destroyed?)\n' "$zp"
    fi
    # oxide: NEVER opool destroy (metaslab-reclaim panic class) — rm -rf.
    rm -rf "$(sed -n 's/^export CELL_DIR=//p' "$ENV_OX")"
    printf '  oxide cell dir removed (artifacts retained: %s/steps)\n' "$SWDIR"
}

if [ "$MODE" != ximport ]; then
    teardown_cells
fi

if [ "$MODE" != compare ]; then
    ximport_pass || true
fi

# ── the verdict ──────────────────────────────────────────────────────────
printf '\n============================================================\n'
printf ' VERDICT (vdev=%s)\n' "$VDEV"
if [ "$MODE" != ximport ]; then
    if [ -n "$FIRST_DATA_DIFF" ]; then
        printf ' first data-region divergence: op=%s\n' "$FIRST_DATA_DIFF"
        printf ' → the operation that makes the two pools differ is: %s\n' "$FIRST_DATA_DIFF"
        printf '   inspect: %s/steps/*/report_*.txt (DEEP word-level dumps)\n' "$SWDIR"
    else
        printf ' all steps: IDENTICAL, LABEL-ONLY or MASKED-IDENTICAL —\n'
        printf ' the pools do NOT diverge (any data-region differences are\n'
        printf ' only §1.1 mask-class words: salt/guid/time/txg).\n'
        printf ' Next: the cross-import oracle (C imports each step image\n'
        printf ' and rewrites what it considers invalid):\n'
        printf '   %s --vdev=%s --mode=ximport --dangerous-ximport\n' "$0" "$VDEV"
    fi
fi
[ -n "$FIRST_DATA_DIFF" ] && printf ' op registry: %s\n' "$(printf '%s ' "${STEPS[@]}")"
printf '============================================================\n'

# A located divergence is the SUCCESS of this harness (it is a locating
# tool); a harness error is exit 1.
exit 0
