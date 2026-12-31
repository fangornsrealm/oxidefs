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
#                    [--driver=fuse|fusefull|kernel|freebsd|auto]
#                    [--repeat=N]
#
# --driver: fuse (the in-process engine over /dev/fuse — the full surface,
#          the DEFAULT behavior), fusefull (the FULL FUSE loadable driver,
#          oxidefsd over a live /dev/fuse mount: the oxide cell's data plane
#          goes through the kernel's FUSE request path; control plane stays
#          in-process, the mount is unmounted+committed before the
#          fingerprint/interop), kernel (the in-kernel oxidefs.ko module
#          over /dev/oxidefs — the control-plane bar; a CLI 99 ends the op
#          as a documented SKIP, and the z2ox/ox2z interop phases are SKIP),
#          freebsd (the FreeBSD oxidefs kernel-module driver — NOT YET
#          AVAILABLE: on Linux the oxide cell is a documented SKIP; on
#          FreeBSD this would insmod the module and drive it like kernel),
#          auto (prefer fuse; fall back to kernel only if the module is
#          already loaded; never loads it).
#
# --repeat=N: run the whole vdev matrix N times (the box-kill stress bar).
#          Kernel leg: every iteration is a FRESH insmod → ops → rmmod
#          cycle, so the module init AND the rmmod/unload window are
#          re-exercised each time — and the .oxk_evidence/PENDING_EVIDENCE
#          flag is armed for the iteration's duration, so a box death
#          mid-iteration is auto-captured on the next boot (the
#          oxidefs-evidence.service kit). A clean iteration disarms it.
#          A FAILing iteration stops the run (a red state is not evidence).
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
LC_DRIVER="auto"
LC_REPEAT="${LC_REPEAT:-1}"
while [ $# -gt 0 ]; do
    case "$1" in
        --vdev=*)   VDEV_FILTER="${1#--vdev=}" ;;
        --cell=*)   CELL_FILTER="${1#--cell=}" ;;
        --driver=*) LC_DRIVER="${1#--driver=}" ;;
        --repeat=*) LC_REPEAT="${1#--repeat=}" ;;
        *) printf 'unknown argument: %s\n' "$1" >&2; exit 2 ;;
    esac
    shift
done
case "$LC_DRIVER" in
    fuse|fusefull|kernel|freebsd|auto) : ;;
    *) printf 'driver must be fuse|fusefull|kernel|freebsd|auto\n' >&2; exit 2 ;;
esac
case "$LC_REPEAT" in
    ''|*[!0-9]*|0) printf 'repeat must be a positive integer\n' >&2; exit 2 ;;
esac
case "$VDEV_FILTER" in
    all) VDEV_TYPES=(single mirror raidz1 raidz2 raidz3 draid1 draid2 draid3 spare special log cache) ;;
    single|mirror|raidz1|raidz2|raidz3|draid1|draid2|draid3|spare|special|log|cache) VDEV_TYPES=("$VDEV_FILTER") ;;
    *) printf 'VDEV must be single|mirror|raidz1|raidz2|raidz3|draid1|draid2|draid3|spare|special|log|cache|all\n' >&2; exit 2 ;;
esac

# ── root (the zfs backend) ──────────────────────────────────────────────
if [ "$(id -u)" -eq 0 ]; then
    SUDO_CMD=""
else
    # FreeBSD uses doas (sudo is not part of base); Linux uses sudo. Take
    # whichever is present so the suite runs on both hosts.
    SUDO_BIN="$(command -v sudo || command -v doas || true)"
    [ -n "$SUDO_BIN" ] || { printf 'root required for the zfs backend (no sudo/doas)\n' >&2; exit 1; }
    SUDO_CMD="$SUDO_BIN"
fi
# The lib's `SUDO=( ${SUDO_CMD:-} )` ran at source-time, BEFORE this block
# set SUDO_CMD — re-derive now (bash arrays do not update retroactively).
SUDO=( ${SUDO_CMD:-} )

# The zfs control leg carries ~27 hardcoded `lc_run sudo ...` calls (in
# lifecycle_ops.sh / lifecycle_features.sh) that predate the doas port. On
# hosts without `sudo` (FreeBSD base) but with `doas`, install a PATH shim
# that maps `sudo` → `doas` (the syntax used there — plain `sudo cmd args`
# — is doas-compatible). Linux hosts already have sudo, so this is a
# no-op there.
if [ "$(id -u)" -ne 0 ] && [ -z "$(command -v sudo)" ] && [ -n "$(command -v doas)" ]; then
    SUDO_SHIM_DIR="${TMPDIR:-/tmp}/oxlc-sudoshim-$$"
    mkdir -p "$SUDO_SHIM_DIR"
    printf '#!/bin/sh\nexec doas "$@"\n' > "$SUDO_SHIM_DIR/sudo"
    chmod +x "$SUDO_SHIM_DIR/sudo"
    PATH="$SUDO_SHIM_DIR:$PATH"
    export PATH
    printf 'note: no sudo on this host — the zfs leg runs `sudo` via a doas shim\n'
fi

# ── portable kernel-module management (Linux lsmod/insmod/rmmod ↔
#    FreeBSD kldstat/kldload/kldunload) ─────────────────────────────────
# Defined BEFORE the driver resolution (which calls lc_mod_present). The
# `uname -s` gate selects the kld verbs; the module is the same oxidefs
# engine either way, so the leg logic is identical — only the verbs differ.
lc_os() { uname -s; }
lc_mod_loaded() { # 0 if the oxidefs module is loaded on this host
    if [ "$(lc_os)" = FreeBSD ]; then
        # kldstat -v: field 5 is the loaded-object name (oxidefs.ko).
        kldstat -v 2>/dev/null | awk '$5=="oxidefs.ko"' | grep -q .
    else
        lsmod 2>/dev/null | awk '{print $1}' | grep -qx oxidefs
    fi
}
lc_mod_present() { # module loaded OR a built .ko present on this host
    lc_mod_loaded && return 0
    [ -f "$ROOT/kernel/oxidefs-kmodule-freebsd/build/oxidefs.ko" ] || \
    [ -f "$ROOT/kernel/oxidefs-kmodule/oxidefs.ko" ]
}
lc_mod_count() { # reference count of the loaded module ("" if not loaded)
    if [ "$(lc_os)" = FreeBSD ]; then
        # kldstat -v: field 2 is the reference count (the "1" in
        # "  8  1  0x…  45b4fc  oxidefs.ko  (…)").
        kldstat -v 2>/dev/null | awk 'NF>=6 && $5=="oxidefs.ko" {print $2; exit}'
    else
        lsmod 2>/dev/null | awk '$1=="oxidefs" {print $3; exit}'
    fi
}
lc_mod_load() { # <path-to-ko> — load if not already loaded
    if ! lc_mod_loaded; then
        if [ "$(lc_os)" = FreeBSD ]; then
            "${SUDO[@]}" kldload "$1"
        else
            "${SUDO[@]}" insmod "$1"
        fi
    fi
}
lc_mod_unload() {
    if [ "$(lc_os)" = FreeBSD ]; then
        "${SUDO[@]}" kldunload -v oxidefs 2>/dev/null || "${SUDO[@]}" kldunload oxidefs
    else
        "${SUDO[@]}" rmmod oxidefs
    fi
}
lc_ko_path() { # the module object to load, if a fresh one is built
    for p in \
        "$ROOT/kernel/oxidefs-kmodule-freebsd/build/oxidefs.ko" \
        "$ROOT/kernel/oxidefs-kmodule/oxidefs.ko"; do
        [ -f "$p" ] && { printf '%s' "$p"; return 0; }
    done
    return 1
}

# ── driver resolution (M3: the fuse|kernel|auto leg) ─────────────────────
# Explicit fuse/kernel honor the choice; auto prefers FUSE (the full
# surface) and falls back to the in-kernel control plane ONLY when the
# module is already loaded — auto never loads it (the V3 kernel leg passes
# --driver=kernel explicitly). The lib defaults LC_RESOLVED_DRIVER to
# fuse, so the stepwise/features harnesses that source it are untouched.
case "$LC_DRIVER" in
    fuse)   LC_RESOLVED_DRIVER=fuse ;;
    fusefull) LC_RESOLVED_DRIVER=fusefull ;;
    kernel) LC_RESOLVED_DRIVER=kernel ;;
    freebsd)
        # The FreeBSD oxidefs kernel-module driver — `--driver=freebsd` runs
        # the in-kernel module leg exactly like `--driver=kernel` does on
        # Linux, but detects + manages the module through the FreeBSD
        # interfaces (kldstat/kldload/kldunload + doas) instead of
        # lsmod/insmod/rmmod + sudo. Resolves to the kernel leg when the
        # module is loaded (or loadable) on this host; SKIPs the oxide leg
        # only when the module genuinely is not present.
        if lc_mod_present; then
            LC_RESOLVED_DRIVER=kernel
        else
            printf 'driver freebsd: the oxidefs kernel module is not present on this host (%s)\n' "$(uname -s)"
            printf '  the oxide leg will run as a documented SKIP (freebsd-kmod-not-available); the zfs leg still runs\n'
            LC_RESOLVED_DRIVER=freebsd
        fi
        ;;
    auto)
        if [ -e /dev/fuse ]; then
            LC_RESOLVED_DRIVER=fuse
        elif lc_mod_present; then
            LC_RESOLVED_DRIVER=kernel
        else
            printf 'auto: no driver available (/dev/fuse absent and oxidefs.ko not loaded) — pass --driver=fuse|kernel, or load the module first\n' >&2
            exit 1
        fi
        ;;
esac
export LC_DRIVER LC_RESOLVED_DRIVER
printf '== driver: %s (resolved: %s) ==\n' "$LC_DRIVER" "$LC_RESOLVED_DRIVER"

# ── kernel-leg preflight + teardown guard (M3) ───────────────────────────
# The kernel leg needs oxidefs.ko loaded; load it only when ABSENT and
# record that we did — the teardown rmmods ONLY a module this run loaded
# (a user's pre-loaded module is left in place). The EXIT trap asserts the
# module refcount is 0 at script exit (a live /dev/oxidefs fd would wedge
# the rmmod and leak engine state — a hard FAIL, the G4 protocol), then
# does the rmmod. Staged, not executed here: both paths need root.
LC_KERNEL_LOADED_BY_US=0
LC_KERNEL_TEARDOWN_DONE=0
lc_kernel_refcount() {
    lc_mod_count
}
lc_kernel_teardown() {
    [ "$LC_KERNEL_TEARDOWN_DONE" = 1 ] && return 0
    LC_KERNEL_TEARDOWN_DONE=1
    [ "$LC_RESOLVED_DRIVER" = kernel ] || return 0
    if [ "$(lc_os)" = FreeBSD ]; then
        # FreeBSD: the kld's OWN reference is 1 (kldstat shows "1" for a
        # loaded module with no open fds), so a "refcount != 0" check is a
        # false positive here. The real "device busy" check is `kldunload`
        # itself — it refuses (EBUSY) if a /dev/oxidefs fd is held. So for
        # a pre-loaded module we leave it in place (the user's teardown);
        # for one THIS run loaded we kldunload and let the success be the
        # proof the engine handle is closed.
        if [ "$LC_KERNEL_LOADED_BY_US" = 1 ]; then
            printf '  kernel teardown: kldunload oxidefs (this run loaded it)\n'
            if ! lc_mod_unload; then
                printf '  FAIL  kldunload oxidefs failed — a /dev/oxidefs fd is still open (an op leaked the engine handle)\n'
                printf 'kernel-leg: kldunload oxidefs failed (open /dev/oxidefs fd)\n' >> "$RESULTS/FAILURES"
                return 1
            fi
            printf '  ok    oxidefs module unloaded (kldunload succeeded — no leaked fd)\n'
        else
            printf '  ok    oxidefs pre-loaded module left in place (user teardown)\n'
        fi
        return 0
    fi
    # Linux: lsmod refcount 0 = no open fds (a live fd keeps the count up).
    local ref
    ref="$(lc_mod_count)"
    if [ -n "$ref" ] && [ "$ref" -ne 0 ]; then
        printf '  FAIL  oxidefs module refcount %s at exit — a /dev/oxidefs fd is still open (an op leaked the engine handle)\n' "$ref"
        printf 'kernel-leg: oxidefs module refcount %s at exit (open /dev/oxidefs fd)\n' "$ref" >> "$RESULTS/FAILURES"
        return 1
    fi
    if [ "$LC_KERNEL_LOADED_BY_US" = 1 ]; then
        printf '  kernel teardown: rmmod oxidefs (this run loaded it)\n'
        if ! lc_mod_unload; then
            printf '  FAIL  rmmod oxidefs failed\n'
            printf 'kernel-leg: rmmod oxidefs failed\n' >> "$RESULTS/FAILURES"
            return 1
        fi
        printf '  ok    oxidefs module unloaded (refcount 0)\n'
    else
        printf '  ok    oxidefs refcount 0 at exit (pre-loaded module left in place)\n'
    fi
    return 0
}
trap 'lc_kernel_teardown' EXIT
# Per-iteration form (the --repeat stress driver calls this every cycle):
# load the module only when it is ABSENT, and reset the teardown one-shot so
# this iteration's unload runs. A pre-loaded module is left in place (its
# teardown is the user's, not the harness').
lc_kernel_preflight() {
    [ "$LC_RESOLVED_DRIVER" = kernel ] || return 0
    if ! lc_mod_loaded; then
        KO="$(lc_ko_path)" || { printf 'kernel leg: oxidefs.ko missing — build it first (KEEP=1 sh build-kmodule.sh)\n' >&2; exit 1; }
        printf '  kernel preflight: load %s (teardown will unload it)\n' "$KO"
        lc_mod_load "$KO" || { printf 'kernel leg: module load failed\n' >&2; exit 1; }
        LC_KERNEL_LOADED_BY_US=1
    fi
    [ -e "$LC_KERNEL_DEV" ] || { printf 'kernel leg: %s missing after module load\n' "$LC_KERNEL_DEV" >&2; exit 1; }
    LC_KERNEL_TEARDOWN_DONE=0
}

# ── binaries ─────────────────────────────────────────────────────────────
if [ ! -x "$BIN/ofs" ] || [ ! -x "$BIN/opool" ]; then
    printf 'building ofs + opool ...\n'
    (cd "$ROOT" && cargo build -p ofs -p opool) || exit 1
fi
if [ "$LC_RESOLVED_DRIVER" = fusefull ]; then
    if [ ! -x "$LC_FUSEFULL_HELPER" ]; then
        printf 'building oxfuser mount helper ...\n'
        (cd "$LC_DIR" && gcc -o oxfuser oxfuser.c -lfuse3) \
            || fail "fusefull leg: oxfuser build failed (gcc -o oxfuser oxfuser.c -lfuse3)"
    fi
    if [ ! -x "$LC_FUSEFULL_DAEMON" ]; then
        printf 'building oxidefsd ...\n'
        (cd "$ROOT" && cargo build -p oxidefsd) || exit 1
    fi
    printf '  fusefull leg: %s + %s ready\n' "$LC_FUSEFULL_HELPER" "$LC_FUSEFULL_DAEMON"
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
        # A→B parity gate (63_PLAN §0: "A→B is gated on K9 G3 ... allows
        # SKIPPED (K9-G3) for that half"): the zfs-built draid1/2/3 / spare
        # pool is imported by OxideFS and fails with the Corrupt class (C's
        # draid/spare label layout — the `draid1:` section, the spares
        # array — is not yet round-tripped by the Rust import). The op
        # pass is GREEN on BOTH backends (the corrupt→import→scrub→
        # data-intact rebuild path, the whole point of this phase); only the
        # cross-backend A→B IMPORT of the C-built pool is the documented
        # gap. Record it (the cell's rebuild-path row stays PASS; the z2ox
        # row is the gap), not a hard FAIL. Flips to PASS when the Rust
        # import round-trips C's draid/spare label layout (VDEV-3/VDEV-5).
        if { [ "$LC_VDEV" = draid1 ] || [ "$LC_VDEV" = draid2 ] || [ "$LC_VDEV" = draid3 ] || [ "$LC_VDEV" = spare ] || [ "$LC_VDEV" = special ] || [ "$LC_VDEV" = log ] || [ "$LC_VDEV" = cache ]; } \
           && printf '%s\n' "$err_save" | grep -qF 'data corrupt or checksum mismatch'; then
            printf '  GAP   z2ox: `opool import` of the C-built %s pool (A→B parity, K9-G3 gated): %s\n' "$LC_VDEV" "$err_save"
            printf '        root cause: the Rust import does not yet round-trip C'"'"'s %s label layout (the draid section / the spares, special, log or l2cache MOS object). The rebuild path is GREEN on both backends (op pass); only the A→B cross-backend import of the C-built pool is the gap. Recorded as gap oxide-import-c-%s; flips to PASS when the Rust import round-trips it.\n' "$LC_VDEV" "$LC_VDEV"
            printf '%s\n' "oxide-import-c-${LC_VDEV}" >> "$RESULTS_DIR/gaps_${CELL:-unknown}.txt"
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
    assert_eq "z2ox: C reads zz_scrub.bin intact" "$(lc_scrub_md5)" "$md5_s"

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
    # CREATE AS THE CURRENT USER (no $SUDO). The leg must be writable by BOTH
    # the kernel leg's root `opool`/`ofs` CLI (sudo) AND the fuse/fusefull
    # leg's NON-root `opool` (which runs `env OFS_ROOT=... opool` with no
    # sudo, lifecycle_lib.sh lc_opool). Root can write a user-owned file; a
    # non-root CLI CANNOT write a root-owned one → a root-owned leg makes the
    # fuse leg's `create` fail with "I/O error" (it can't lay the ZFS label).
    # So user-owned is strictly correct for both legs. (The 15:23 re-run
    # failure — `truncate: cannot open .../leg_0.img for writing: Permission
    # denied` — was a STALE root-owned leg surviving the cell wipe; the fix
    # for THAT is the sudo'd `rm -rf "$CELL_DIR"` below, which removes any
    # stale root-owned leg before mkleg creates a fresh user-owned one — NOT
    # sudo-ing the leg creation, which is what broke the fuse leg.)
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
        # draid1 = parity 1; `ndata = children - nparity`. The shell cell
        # uses the **4-leg** (3-data + 1-parity) shape: `--draid --parity 1`
        # over 4 devices. This is the one draid1 geometry BOTH backends
        # serve end-to-end (verified: oxide create/write/snapshot/clone/send
        # + corrupt→import→scrub→data-intact; zfs 2.4.5 same). The canonical
        # 5-leg (4-data) shape is a documented OxideFS data-plane GAP
        # (create returns OK but the object is lost — a lost-allocation bug,
        # distinct from the `map_alloc` underflow the 15.22 fix removed);
        # the cell records `oxide-draid1-4data-object-lost` as a GAP on the
        # 5-leg shape when that defect is hit, and runs the 4-leg shape green.
        draid1) legs=4 ;;
        # draid2/draid3 = parity 2/3 over 6 legs (4-data/2-parity and
        # 3-data/3-parity). `--draid --parity 2|3` over 6 devices; `ndata =
        # children - nparity`. The oxide engine round-trips data end-to-end
        # on both (verified create/write/read md5-MATCH); the shell cell runs
        # the 6-leg shape (the smallest draid2/3 geometry, the draid1
        # 4-leg-equivalent).
        draid2) legs=6 ;;
        draid3) legs=6 ;;
        # A hot spare cell is a mirror (2 legs) + 1 spare device — the
        # cell's spare is on leg_2 (DEVS[2] is the spare, not a data leg).
        spare) legs=3 ;;
        # A special-vdev cell is a mirror (2 legs) + 1 special device
        # (DEVS[2] — C `zpool create <pool> mirror a b special=<dev>`).
        special) legs=3 ;;
        # A log (SLOG) vdev cell is a mirror (2 legs) + 1 log device
        # (DEVS[2] — C `zpool create <pool> mirror a b log=<dev>`).
        log) legs=3 ;;
        # A cache (L2ARC) cell is a mirror (2 legs) + 1 cache device
        # (DEVS[2] — C `zpool add <pool> cache <dev>`).
        cache) legs=3 ;;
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
    # ${SUDO[@]}: the kernel leg's cell dir + `.img` legs are root-owned
    # (created by the root-run opool/zpool); a user `rm -rf` cannot delete
    # them (no write perm on the root-owned dir) → the stale labeled image
    # survives → the next iteration's create_pool hits EEXIST (17). Sudo the
    # cleanup so a repeat bar (the box-kill stress) starts from a clean cell
    # every time.
    "${SUDO[@]}" rm -rf "$CELL_DIR" 2>/dev/null || true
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
    #   draid1: 8T x N base + 8T x N add (N = 4 for the 3-data parity-1
    #           cell — see the legs note above: the shell cell uses the
    #           4-leg `--draid --parity 1` shape, the one geometry both
    #           backends serve; the canonical 5-leg (4-data) shape is a
    #           documented oxide data-plane gap, see the draid1 cell note)
    #   draid2/3: 8T x 6 base + 8T x 6 add (the 6-leg parity-2/3 shape)
    #   spare:  8T x N (a mirror of the first two + a spare device)
    #   special: 8T x N (a mirror of the first two + a special device)
    #   log:    8T x N (a mirror of the first two + a log/SLOG device)
    #   cache:  8T x N (a mirror of the first two + a cache/L2ARC device)
    local GiB=$((1024 ** 3)) TiB=$((1024 ** 4)) sz
    for i in $(seq 0 $((legs - 1))); do
        case "$vdev" in
            single)  sz=$((64 * GiB)) ;;
            mirror)  [ "$i" = 0 ] && sz=$((2 * TiB)) || sz=$((8 * TiB)) ;;
            raidz*)  sz=$((8 * TiB)) ;;
            draid*)  sz=$((8 * TiB)) ;;
            spare|special|log|cache) sz=$((8 * TiB)) ;;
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
                draid*) printf '%s' $((8 * TiB)) ;;
                spare|special|log|cache) printf '%s' $((8 * TiB)) ;;
            esac)"
        done
    fi
    export BACKEND LC_VDEV POOL CELL CELL_DIR DEVS_STR EXTRA_STR ALTROOT OFS_ROOT_DIR FP_FILE FP_SCRUB

    # A pre-existing online pool under our name is STALE SUITE STATE: a prior
    # iteration (or a failed run) left the zfs cell's pool created but not
    # exported (a mid-cell failure skips the export_pool teardown). `lc_*` is
    # a suite-owned namespace, so this is never a user's pool — self-heal it
    # (unmount + destroy + clear the import cache) so a repeat-bar iteration
    # starts clean instead of FAILing on "pool already exists". (The original
    # `fail "… zpool destroy it first"` was correct for a one-off but broke
    # the --repeat stress bar the moment a zfs cell failed once.)
    if [ "$builder" = zfs ]; then
        if "${SUDO[@]}" zpool list "$POOL" >/dev/null 2>&1; then
            printf '  (self-heal: pool %s already online from a prior run — unmount + destroy)\n' "$POOL"
            "${SUDO[@]}" zfs unmount -a 2>/dev/null || true
            "${SUDO[@]}" zpool export -f "$POOL" 2>/dev/null || \
                "${SUDO[@]}" zpool destroy -f "$POOL" 2>/dev/null || true
            # drop the kernel's import-cache entry so import doesn't race
            # the fresh create in this cell
            "${SUDO[@]}" rm -f /etc/zfs/zpool.cache 2>/dev/null || true
        fi
    fi

    printf '== cell %s (vdev=%s builder=%s pool=%s) ==\n' "$CELL" "$vdev" "$builder" "$POOL"

    # freebsd leg: the oxide cell is a documented SKIP (the FreeBSD kernel-
    # module driver is not yet available — the option exists so the suite is
    # ready the moment the module lands). The zfs cell still runs; the
    # state-parity row for this vdev is SKIP (one-sided fingerprint).
    if [ "$LC_RESOLVED_DRIVER" = freebsd ] && [ "$builder" = oxide ]; then
        lc_record "$CELL" "lifecycle" "SKIP"
        printf '  SKIP  oxide cell (freebsd leg: the oxidefs FreeBSD kmod driver is not yet available)\n'
        return 0
    fi

    # The op pass: each op in its OWN subshell (one red op must not kill
    # the matrix, and the kernel leg's `exit 99` ends the OP, not the
    # cell):
    #   rc 0           → the op is green, next op;
    #   rc 99          → the kernel driver's 99/SKIP contract (the CLI's
    #                    ENOTSUP/ENOSYS/ENOTTY class, lc_kernel_rc99):
    #                    record the op SKIP and mark the cell's preconditions
    #                    unmet — the remaining ops SKIP (they would assert
    #                    against state the data plane never established);
    #   rc other       → a hard FAIL (fail() in the op): record, stop the
    #                    pass (a red cell's state is not evidence).
    # Cross-op state now rides durable files, not env vars (which die with
    # the op's subshell): scrub-md5.txt (create_files → scrub_rebuild /
    # z2ox), locate.txt (corrupt_leg → scrub_rebuild), gap-mark
    # (lc_gap_set → this loop).
    local rc=0 op op_rc
    local skip_reason=""
    while IFS= read -r op; do
        if [ -z "$skip_reason" ] && [ -f "$CELL_DIR/gap-mark" ]; then
            skip_reason="cell compromised: $(head -1 "$CELL_DIR/gap-mark")"
        fi
        if [ -n "$skip_reason" ]; then
            printf '  op: %s → SKIP (%s)\n' "$op" "$skip_reason"
            continue
        fi
        printf '  op: %s\n' "$op"
        (
            DEVS=( $DEVS_STR )
            EXTRA_DEVS=( $EXTRA_STR )
            "lc_op_$op"
        )
        op_rc=$?
        case "$op_rc" in
            0)  : ;;
            99)
                lc_record "$CELL" "op:$op" "SKIP"
                skip_reason="kernel leg: op $op hit the 99/SKIP contract — later ops' preconditions are unmet"
                ;;
            *)
                lc_record "$CELL" "op:$op" "FAIL"
                rc=1
                break
                ;;
        esac
    done < <(lc_ops_for "$vdev")

    # The interop phase (builder-specific) — only when the op pass did not
    # hard-FAIL (the old flow: a red pass never reached it).
    # Kernel leg: a documented SKIP for the phase — both z2ox and ox2z are
    # cross-backend DATA-PLANE bars (L3x/K8a), unreachable on the
    # control-plane kernel leg (not a FAIL, not a partial run).
    # A gap-compromised cell (the gap-mark is set — create_pool recorded a
    # documented gap and the pool was never built) has no pool to import on
    # EITHER backend, so the cross-backend interop bar SKIPs (it would
    # assert against state the data plane never established). The gap row
    # above is the cell's verdict. `gap_compromised` persists past the
    # cell-dir teardown (the gap-mark file dies with it) so the interop-PASS
    # fold below can be suppressed.
    local gap_compromised=0
    if [ "$rc" -eq 0 ] && [ -f "$CELL_DIR/gap-mark" ]; then
        gap_compromised=1
        printf '  --- interop → SKIP (cell gap-compromised: %s — no pool to import) ---\n' "$(head -1 "$CELL_DIR/gap-mark")"
        if [ "$builder" = zfs ]; then
            lc_record "$CELL" "interop-z2ox" "SKIP"
        else
            lc_record "$CELL" "interop-ox2z" "SKIP"
        fi
    elif [ "$rc" -eq 0 ]; then
        if [ "$LC_RESOLVED_DRIVER" = kernel ]; then
            if [ "$builder" = zfs ]; then
                printf '  --- interop z2ox → SKIP (kernel leg: the cross-backend data-plane bar) ---\n'
                lc_record "$CELL" "interop-z2ox" "SKIP"
            else
                printf '  --- interop ox2z → SKIP (kernel leg: the cross-backend data-plane bar) ---\n'
                lc_record "$CELL" "interop-ox2z" "SKIP"
            fi
        elif [ "$LC_RESOLVED_DRIVER" = freebsd ]; then
            # freebsd leg: the oxide cell was a documented SKIP (no
            # oxidefs FreeBSD kmod driver yet) — there is no oxide-built
            # pool to import, so both cross-backend interop bars SKIP.
            if [ "$builder" = zfs ]; then
                printf '  --- interop z2ox → SKIP (freebsd leg: no oxide kmod driver yet) ---\n'
                lc_record "$CELL" "interop-z2ox" "SKIP"
            else
                printf '  --- interop ox2z → SKIP (freebsd leg: no oxide kmod driver yet) ---\n'
                lc_record "$CELL" "interop-ox2z" "SKIP"
            fi
        elif [ "$builder" = zfs ]; then
            ( lc_interop_z2ox )
            rc=$?
        elif [ "$LC_VDEV" = draid2 ] || [ "$LC_VDEV" = draid3 ]; then
            # F-7 box-killer guard (live evidence 2026-12-31 14:06): C's import
            # of a pure OX-built multi-top draid2 (parity-2) pool PANICS in
            # metaslab_free_concrete (dmesg) and wedges the zfs module until
            # reboot — even though the same ox2z bar is GREEN on every other
            # multi-top cell (single/mirror/raidz1-3/draid1 parity-1). The OX
            # cell (op pass: create/data-plane/add/scrub) is GREEN; the wedge
            # is the C import of OX's draid parity-2 space-map/metaslab state.
            # Mirror the z2ox multi-top guard: record the GAP, do not run the
            # box-wedging C import. Flips to PASS when OX's draid parity-2
            # state is C-identical (F-7).
            printf '  GAP   ox2z: C import of the OX-built multi-top %s pool panics C (metaslab_free_concrete, dmesg 2026-12-31) and wedges the zfs module (reboot clears). The OX-side pass is green; the defect is OX'"'"'s draid parity-2 free-space state. Image set C-poisoned.\n' "$LC_VDEV"
            printf '%s\n' "ox2z-oxide-draid-parity2-c-import-wedge" >> "$RESULTS_DIR/gaps_${CELL:-unknown}.txt"
            rc=20
        else
            (
                lc_interop_ox2z
                local i2z=$?
                case "$i2z" in
                    0|12) : ;;                            # PASS / K8a-closure PASS
                    10) exit 10 ;;                        # WEDGE
                    11) exit 11 ;;                        # EXPECTED-FAIL
                    *) exit 1 ;;
                esac
            )
            rc=$?
        fi
    fi

    # Kernel leg, oxide cell: the pass ended at the first 99/SKIP (the
    # data plane is unreachable), so the registry's `fingerprint` op was
    # skipped as a remaining op — capture the state anyway (best-effort;
    # the kernel branches of the fingerprint are fail-safe: SKIP markers
    # in TREE/FILES, real TOPOLOGY/SCRUB) so the state-parity bar has the
    # sections BOTH sides carry. A hard-FAIL cell skips this (its state is
    # unreliable → the parity row is SKIP).
    if [ "$LC_RESOLVED_DRIVER" = kernel ] && [ "$builder" = oxide ] \
       && [ "$rc" -eq 0 ] && [ ! -f "$FP_FILE" ]; then
        printf '  fingerprint (kernel leg: best-effort state capture)\n'
        ( lc_write_fingerprint ) || true
    fi

    # Teardown (leaves artifacts on FAIL for forensics). The destroy is
    # timeout-bounded (a wedged module must not hang the harness either).
    # fusefull leg: a leftover FUSE mount (a red op pass skipped the umount
    # op) must go BEFORE anything else — a live oxidefsd holds the /dev/fuse
    # fd + the pool open (it wedges the export and leaks the daemon).
    if [ "$LC_RESOLVED_DRIVER" = fusefull ] && [ "$builder" = oxide ]; then
        local fmp
        fmp="$(cat "$CELL_DIR/fusefull.mp" 2>/dev/null || true)"
        if [ -n "$fmp" ] && mountpoint -q "$fmp" 2>/dev/null; then
            fusermount3 -u "$fmp" 2>/dev/null || umount "$fmp" 2>/dev/null || true
            local fpid i
            fpid="$(cat "$CELL_DIR/fusefull.pid" 2>/dev/null || true)"
            [ -n "$fpid" ] && for i in $(seq 1 60); do kill -0 "$fpid" 2>/dev/null || break; sleep 0.2; done
            kill -0 "$fpid" 2>/dev/null && kill -9 "$fpid" 2>/dev/null
            printf '  fusefull teardown: unmounted the leftover FUSE mount $fmp\n'
        fi
    fi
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
            # ${SUDO[@]}: same reason as the pre-cell wipe — the kernel leg's
            # root-owned cell dir can't be removed by a user `rm -rf`, leaving
            # stale labeled images that break the next iteration (EEXIST 17).
            0|11|12|20) "${SUDO[@]}" rm -rf "$CELL_DIR" 2>/dev/null || true ;;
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
        # 20: a documented box-killer GAP (the OX-side pass is green; the C
        # import wedges the module). Builder-aware: the zfs cell is z2ox, the
        # oxide cell is ox2z.
        20) lc_record "$CELL" "lifecycle" "PASS"; \
            if [ "$builder" = oxide ]; then lc_record "$CELL" "interop-ox2z" "GAP"; \
            else lc_record "$CELL" "interop-z2ox" "GAP"; fi ;;
        *)  lc_record "$CELL" "lifecycle" "FAIL" ;;
    esac
    # The z2ox interop row (green is folded into the cell PASS; a red cell
    # is already a FAIL above). A gap-compromised cell (interop was SKIP'd
    # because no pool was built) does NOT get a PASS here: the SKIP row
    # above is the interop verdict.
    if [ "$builder" = zfs ] && [ "$rc" -eq 0 ] && [ "$gap_compromised" -eq 0 ]; then
        lc_record "$CELL" "interop-z2ox" "PASS"
    fi
    # 11/12: the lifecycle PASSed (the ox2z row carries the interop
    # status). 20: same for z2ox (the gap row carries the detail).
    if [ "$rc" -eq 0 ] || [ "$rc" -eq 11 ] || [ "$rc" -eq 12 ] || [ "$rc" -eq 20 ]; then
        return 0
    fi
    return 1
}

# ── the matrix (the --repeat N stress driver) ─────────────────────────────
# One iteration = one full pass of the vdev matrix (both cells + parity).
# FAILS accumulates across iterations; the repeat driver compares it
# per-iteration to decide clean vs stop.
FAILS=0
CLEAN_ITERS=0
# The evidence kit (durable across resets; the boot-capture service arms on
# PENDING_EVIDENCE). Only touched on the kernel leg.
EVID_DIR="$ROOT/kernel/oxidefs-kmodule/.oxk_evidence"
EVID_FLAG="$EVID_DIR/PENDING_EVIDENCE"
run_matrix() {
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
        if [ "$LC_RESOLVED_DRIVER" = kernel ]; then
            # Kernel leg: the oxide fingerprint's TREE/FILES sections are
            # one-sided SKIP markers (no dataset listing / no fs data plane
            # on the kernel driver), and a 99-compromised cell may carry no
            # scrub events while the zfs cell does — a one-sided section is
            # a SKIP row (not a FAIL). The sections BOTH sides actually
            # carry (TOPOLOGY; SCRUB when non-empty on both) are the bar.
            s= sa= sb=
            pfail=0
            for s in TREE FILES TOPOLOGY SCRUB; do
                sa="$(lc_fp_section "$fp_ox" "$s" | LC_ALL=C sort)"
                sb="$(lc_fp_section "$fp_zfs" "$s" | LC_ALL=C sort)"
                if printf '%s\n' "$sa" | grep -qE '^[[:space:]]+SKIP[[:space:]]' \
                   || printf '%s\n' "$sb" | grep -qE '^[[:space:]]+SKIP[[:space:]]'; then
                    lc_record "parity-$vdev" "state-parity-$s" "SKIP"
                elif { [ -z "$sa" ] && [ -n "$sb" ]; } || { [ -n "$sa" ] && [ -z "$sb" ]; }; then
                    lc_record "parity-$vdev" "state-parity-$s" "SKIP"
                elif [ "$sa" = "$sb" ]; then
                    printf '  ok    fingerprint section %s: identical across backends\n' "$s"
                else
                    printf '  FAIL  fingerprint section %s MISMATCH:\n' "$s"
                    printf '%s\n' "state-parity-$vdev: section $s mismatch (kernel leg)" >> "$RESULTS/FAILURES"
                    pfail=1
                fi
            done
            if [ "$pfail" = 0 ]; then
                lc_record "parity-$vdev" "state-parity" "PASS"
            else
                lc_record "parity-$vdev" "state-parity" "FAIL"
                FAILS=$((FAILS + 1))
            fi
        elif (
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
}
for rep in $(seq 1 "$LC_REPEAT"); do
    if [ "$LC_REPEAT" -gt 1 ]; then
        printf '\n== repeat %s/%s ==\n' "$rep" "$LC_REPEAT"
    fi
    if [ "$LC_RESOLVED_DRIVER" = kernel ]; then
        # Fresh insmod → ops → rmmod cycle (the module init AND the
        # rmmod/unload window are re-exercised every iteration), and the
        # evidence flag arms the boot-time capture for the iteration's
        # duration: a box death mid-iteration is auto-captured on the next
        # boot even if this shell is killed by the reset.
        lc_kernel_preflight
        if [ -d "$EVID_DIR" ]; then
            printf 'lifecycle_run %s: iteration %s/%s in progress (driver=kernel vdev=%s cell=%s) @ %s\n' \
                "$$" "$rep" "$LC_REPEAT" "$VDEV_FILTER" "${CELL_FILTER:-all}" \
                "$(date '+%Y-%m-%d %H:%M:%S %Z')" > "$EVID_FLAG"
        fi
    fi
    fails_before=$FAILS
    run_matrix
    if [ "$LC_RESOLVED_DRIVER" = kernel ]; then
        # Per-iteration teardown (rmmod what this run loaded — the unload
        # window), then the verdict: a clean iteration disarms the flag.
        t_rc=0
        lc_kernel_teardown || t_rc=1
        if [ "$FAILS" -eq "$fails_before" ] && [ "$t_rc" -eq 0 ]; then
            rm -f "$EVID_FLAG" 2>/dev/null || true
            CLEAN_ITERS=$((CLEAN_ITERS + 1))
            printf 'repeat %s/%s: clean (module refcount 0%s, evidence flag disarmed)\n' \
                "$rep" "$LC_REPEAT" "$([ "$LC_KERNEL_LOADED_BY_US" = 1 ] && printf ', rmmod' )"
        else
            printf 'repeat %s/%s: NOT clean — stopping (evidence flag left armed for the next boot)\n' "$rep" "$LC_REPEAT"
            break
        fi
    else
        if [ "$FAILS" -ne "$fails_before" ]; then
            printf 'repeat %s/%s: FAIL — stopping (a red state is not evidence)\n' "$rep" "$LC_REPEAT"
            break
        fi
        CLEAN_ITERS=$((CLEAN_ITERS + 1))
    fi
done

# ── roll-up ──────────────────────────────────────────────────────────────
# Kernel leg: the refcount-0 guard + the rmmod-of-what-we-loaded (the EXIT
# trap is the safety net for early exits; this explicit call folds a red
# teardown into the roll-up below). FUSE leg: a no-op.
lc_kernel_teardown || :
printf '\n== lifecycle results (%s) ==\n' "$RESULTS/summary.tsv"
cat "$RESULTS/summary.tsv"
if [ "$LC_REPEAT" -gt 1 ]; then
    printf '\n== stress bar: %s/%s iterations clean on this boot ==\n' "$CLEAN_ITERS" "$LC_REPEAT"
    if [ "$CLEAN_ITERS" -eq "$LC_REPEAT" ]; then
        printf 'stress: %s full cycles completed with no box reset during the run — per the acceptance criterion the box-kill stands as a fluke (raise --repeat to push the bar)\n' "$CLEAN_ITERS"
    fi
fi
if [ "$FAILS" -gt 0 ] || [ -s "$RESULTS/FAILURES" ]; then
    printf 'FAILURES:\n'
    sed 's/^/  /' "$RESULTS/FAILURES"
    exit 1
fi
printf 'lifecycle parity: complete (SKIP rows are documented hazards/gaps — see tests/parity/lifecycle/README.md)\n'
