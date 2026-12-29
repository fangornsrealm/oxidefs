#!/usr/bin/env bash
# bench_lifecycle.sh — the full-lifecycle benchmark (make bench-lifecycle).
#
# Exercises the lifecycle test suite's operations as a BENCHMARK: the full
# iteration for every VDEV type and algorithm (feature) type, on every
# available backend, and reports a table with:
#
#   columns — the iterations (the suite's op registry: create_pool …
#             export_pool, in the suite's order — 31 columns; the two
#             add-ops fold into one `add_vdev` column and the redundant
#             tail's corrupt/import/scrub into one `corrupt_rebuild`
#             column — see bench_ops.sh)
#   rows    — the backends (the suite's six):
#
#   zfs              the C OpenZFS kernel module (zpool/zfs) — the oracle
#   oxide-fuse       OxideFS FUSE backend (the in-process engine over
#                    oxidefs-server::control — `ofs`/`opool` + OFS_ROOT)
#   oxide-kernel     OxideFS linux kernel module (oxidefs.ko,
#                    /dev/oxidefs ioctls — `--driver=kernel`)
#   oxide-fuse-driver OxideFS FUSE driver (the full FUSE loadable
#                    filesystem: oxidefsd over a live /dev/fuse mount)
#   freebsd-kmod     OxideFS FreeBSD kernel module (kldload; SKIPs on
#                    non-FreeBSD hosts or when the .ko is not built)
#   freebsd-fuse     OxideFS FreeBSD FUSE driver (oxidefsd on FreeBSD;
#                    SKIPs when the oxidefsd binary is not built for
#                    FreeBSD)
#
# Each (backend, vdev, feature) cell runs the full op pass R times (the
# suite's --repeat stress-bar form) and the table reports the MEDIAN
# per-op milliseconds (the mean is noisy against the C kernel's txg
# pacing; the median is the suite's own stress-bar statistic). Status
# vocabulary per cell: PASS (green pass), SKIP (a documented row: the
# driver's 99 not-implemented contract / the feature's engine boundary),
# FAIL (a red op — the pass stopped there; the table shows the last green
# op + the FAIL op + the unrun rest as `–`).
#
# Timing is per op (bash %N wall clock; each op's interval includes its
# assertions — the bar is the op + proof, as in the suite).
#
# Usage:
#   bench_lifecycle.sh [--vdev=NAME|all] [--feature=KIND=VALUE|all]
#                      [--backend=NAME|all] [--repeat=N] [--keep]
#
# Defaults: all vdevs (single|mirror|raidz1|raidz2|raidz3|draid1|
# draid2|draid3), all features (defaults + checksum + compression +
# encryption values of the features matrix), all AVAILABLE backends,
# repeat=3 (odd, the median is the middle).
#
# Results: tests/bench/results/
#   bench_ops.tsv       the raw per-op records (backend, vdev, feature,
#                       op, PASS|SKIP|FAIL, ms)
#   bench_cells.tsv     the per-cell roll-up (status + median total)
#   bench_table.tsv     the table above (rows = backends, columns = the
#                       iterations) — one block per (vdev, feature)
#   bench_table.md      the same, Markdown
#
# Exit: 0 (a cell SKIP is a documented row, not a failure); 1 on any FAIL
# (the raw tsv carries which).

set -u

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
LC_DIR="$ROOT/tests/parity/lifecycle"
RESULTS_DIR="$HERE/results"
mkdir -p "$RESULTS_DIR"
: > "$RESULTS_DIR/bench_ops.tsv"
: > "$RESULTS_DIR/bench_cells.tsv"
# The parity suite's fail() appends the FAIL line here — truncate it so it
# reflects THIS run, not a prior one (the bench reuses the lib's fail()).
: > "$RESULTS_DIR/FAILURES"

# ── root (the zfs backend + the kernel module leg) ───────────────────────
if [ "$(id -u)" -eq 0 ]; then
    SUDO_CMD=""
else
    SUDO_BIN="$(command -v sudo 2>/dev/null || command -v doas 2>/dev/null || true)"
    [ -n "$SUDO_BIN" ] || { printf 'root required for the zfs backend (no sudo/doas)\n' >&2; exit 1; }
    SUDO_CMD="$SUDO_BIN"
fi
SUDO=( ${SUDO_CMD:-} )
export SUDO_CMD
# The dmesg guard + `lc_run_c` run under ${SUDO[@]} inside the lib — the
# lib re-derives it from SUDO_CMD at source time.

# ── arguments ────────────────────────────────────────────────────────────
VDEV_FILTER="all"
FEATURE_FILTER="all"
BACKEND_FILTER="all"
LC_REPEAT="${LC_REPEAT:-3}"
KEEP=0
while [ $# -gt 0 ]; do
    case "$1" in
        --vdev=*)    VDEV_FILTER="${1#--vdev=}" ;;
        --feature=*) FEATURE_FILTER="${1#--feature=}" ;;
        --backend=*) BACKEND_FILTER="${1#--backend=}" ;;
        --repeat=*)  LC_REPEAT="${1#--repeat=}" ;;
        --keep)      KEEP=1 ;;
        *) printf 'unknown argument: %s\n' "$1" >&2; exit 2 ;;
    esac
    shift
done
case "$LC_REPEAT" in
    ''|*[!0-9]*|0) printf 'repeat must be a positive integer\n' >&2; exit 2 ;;
esac

# ── the axes ─────────────────────────────────────────────────────────────
# The filter is comma-separated (a full-matrix run passes many vdevs in
# ONE invocation so the per-op records accumulate in the single
# bench_ops.tsv — separate invocations truncate each other's results).
ALL_VDEVS=(single mirror raidz1 raidz2 raidz3 draid1 draid2 draid3)
VDEV_TYPES=()
if [ "$VDEV_FILTER" = all ]; then
    VDEV_TYPES=( "${ALL_VDEVS[@]}" )
else
    for v in ${VDEV_FILTER//,/ }; do
        FOUND=0
        for a in "${ALL_VDEVS[@]}"; do [ "$a" = "$v" ] && FOUND=1; done
        [ "$FOUND" = 1 ] || { printf 'unknown vdev: %s\n' "$v" >&2; exit 2; }
        VDEV_TYPES+=("$v")
    done
fi

# The feature axis (the suite's feature-matrix values — the "algorithm
# types": checksum / compression / encryption — plus the defaults
# baseline, the suite's default-feature lifecycle pass).
FEATURES=(
    "defaults"
    "checksum=fletcher2"
    "checksum=sha256"
    "checksum=sha512"
    "checksum=skein"
    "checksum=edonr"
    "checksum=blake3"
    "checksum=noparity"
    "compression=lz4"
    "compression=zle"
    "compression=lzjb"
    "compression=gzip-1"
    "compression=gzip-7"
    "compression=gzip-8"
    "compression=gzip-9"
    "encryption=aes-128-ccm"
    "encryption=aes-192-ccm"
    "encryption=aes-256-ccm"
    "encryption=aes-128-gcm"
    "encryption=aes-192-gcm"
    "encryption=aes-256-gcm"
)
if [ "$FEATURE_FILTER" != all ]; then
    NEWF=()
    for f in ${FEATURE_FILTER//,/ }; do
        FOUND=0
        for a in "${FEATURES[@]}"; do [ "$a" = "$f" ] && FOUND=1; done
        [ "$FOUND" = 1 ] || { printf 'unknown feature: %s\n' "$f" >&2; exit 2; }
        NEWF+=("$f")
    done
    FEATURES=( "${NEWF[@]}" )
fi

# ── backend availability (the six, as the suite resolves them) ──────────
lc_os() { uname -s; }
HAVE_ZFS=0
command -v zpool >/dev/null 2>&1 && HAVE_ZFS=1
HAVE_OXIDE_FUSE=0
if [ -x "$ROOT/target/debug/opool" ] && [ -x "$ROOT/target/debug/ofs" ]; then
    HAVE_OXIDE_FUSE=1
fi
HAVE_OXIDE_KERNEL=0
if [ "$HAVE_OXIDE_FUSE" = 1 ]; then
    if [ -e /sys/module/oxidefs ] && [ -e /dev/oxidefs ]; then
        HAVE_OXIDE_KERNEL=1
    elif [ -f "$ROOT/kernel/oxidefs-kmodule/oxidefs.ko" ]; then
        HAVE_OXIDE_KERNEL=1
    fi
fi
HAVE_OXIDE_FUSE_DRIVER=0
if [ "$HAVE_OXIDE_FUSE" = 1 ] && [ -e /dev/fuse ] && [ "$(lc_os)" = Linux ]; then
    if [ ! -x "$LC_DIR/oxfuser" ] && command -v gcc >/dev/null 2>&1 && command -v pkg-config >/dev/null 2>&1 && pkg-config --exists fuse3; then
        printf 'building the fusefull mount helper (oxfuser) ...\n'
        ( cd "$LC_DIR" && gcc -o oxfuser oxfuser.c -lfuse3 ) || true
    fi
    if [ -x "$LC_DIR/oxfuser" ] && [ -x "$ROOT/target/debug/oxidefsd" ]; then
        HAVE_OXIDE_FUSE_DRIVER=1
    fi
fi
# The two FreeBSD backends are FreeBSD-ONLY by definition (the suite's
# --driver=freebsd contract: "NOT YET AVAILABLE: on Linux the oxide cell
# is a documented SKIP; on FreeBSD this would insmod the module and drive
# it like kernel" — and the FUSE leg's FreeBSD form). On this host they
# record SKIP (the row exists so the table is complete + ready the moment
# they run on a FreeBSD box); on FreeBSD they are available per the
# module/daemon gates.
HAVE_FREEBSD_KMOD=0
HAVE_FREEBSD_FUSE=0
if [ "$(lc_os)" = FreeBSD ]; then
    [ -f "$ROOT/kernel/oxidefs-kmodule-freebsd/build/oxidefs.ko" ] && HAVE_FREEBSD_KMOD=1
    [ -x "$ROOT/target/debug/oxidefsd" ] && HAVE_FREEBSD_FUSE=1
fi

BACKENDS=(
    "zfs:$HAVE_ZFS"
    "oxide-fuse:$HAVE_OXIDE_FUSE"
    "oxide-kernel:$HAVE_OXIDE_KERNEL"
    "oxide-fuse-driver:$HAVE_OXIDE_FUSE_DRIVER"
    "freebsd-kmod:$HAVE_FREEBSD_KMOD"
    "freebsd-fuse:$HAVE_FREEBSD_FUSE"
)
if [ "$BACKEND_FILTER" != all ]; then
    # Comma-separated list (a multi-backend run in ONE invocation so the
    # per-op records accumulate in the single bench_ops.tsv — separate
    # invocations truncate each other's results).
    NEW=()
    for want in ${BACKEND_FILTER//,/ }; do
        FOUND=0
        for row in "${BACKENDS[@]}"; do
            [ "${row%%:*}" = "$want" ] && FOUND=1 && NEW+=("$row")
        done
        [ "$FOUND" = 1 ] || { printf 'unknown backend: %s (zfs|oxide-fuse|oxide-kernel|oxide-fuse-driver|freebsd-kmod|freebsd-fuse)\n' "$want" >&2; exit 2; }
    done
    BACKENDS=( "${NEW[@]}" )
fi

# ── suite plumbing (the lib + the suite's op implementations) ────────────
# The lib derives RESULTS_DIR + WORK from ITS OWN location (tests/parity/
# lifecycle/results) AT SOURCE TIME — so the bench results dir must be set
# BEFORE the source, not after (the lib's assignments would otherwise win;
# the ops' recording files + the tables all key off RESULTS_DIR).
RESULTS_DIR="$HERE/results"
export RESULTS_DIR
. "$LC_DIR/lifecycle_lib.sh"
RESULTS_DIR="$HERE/results"   # the lib honored ${RESULTS_DIR:-…}; pin it here
                               # too (lifecycle_ops.sh re-sources the lib —
                               # the env pin + the lib's :- form keep it).
export RESULTS_DIR
# WORK (the ops' temp dir: c_out.txt / err.txt / streams) — a static dir
# (the cell dir is rm -rf'd by the teardown; run_cell re-points WORK at
# $CELL_DIR/bench-work, which is created before any op runs).
WORK="$RESULTS_DIR/work/.static"
mkdir -p "$WORK"
export WORK
. "$LC_DIR/lifecycle_ops.sh"
. "$HERE/bench_ops.sh"

# ── kernel-leg plumbing (the suite's preflight/teardown, sourced form) ──
# Defined here (not from lifecycle_run.sh, which is a driver, not a lib):
# the same verbs the suite uses (kldstat/kldload/kldunload ↔
# lsmod/insmod/rmmod), module load-once + rmmod-only-what-we-loaded.
lc_mod_loaded() {
    if [ "$(lc_os)" = FreeBSD ]; then
        kldstat -v 2>/dev/null | awk '$5=="oxidefs.ko"' | grep -q .
    else
        lsmod 2>/dev/null | awk '{print $1}' | grep -qx oxidefs
    fi
}
lc_mod_present() {
    lc_mod_loaded && return 0
    [ -f "$ROOT/kernel/oxidefs-kmodule-freebsd/build/oxidefs.ko" ] || [ -f "$ROOT/kernel/oxidefs-kmodule/oxidefs.ko" ]
}
lc_mod_load() {
    lc_mod_loaded && return 0
    if [ "$(lc_os)" = FreeBSD ]; then "${SUDO[@]}" kldload "$1"; else "${SUDO[@]}" insmod "$1"; fi
}
lc_mod_unload() {
    if [ "$(lc_os)" = FreeBSD ]; then
        "${SUDO[@]}" kldunload -v oxidefs 2>/dev/null || "${SUDO[@]}" kldunload oxidefs
    else
        "${SUDO[@]}" rmmod oxidefs
    fi
}
lc_mod_count() {
    if [ "$(lc_os)" = FreeBSD ]; then
        kldstat -v 2>/dev/null | awk 'NF>=6 && $5=="oxidefs.ko" {print $2; exit}'
    else
        lsmod 2>/dev/null | awk '$1=="oxidefs" {print $3; exit}'
    fi
}
LC_KERNEL_LOADED_BY_US=0
lc_kernel_preflight() {
    [ "$BENCH_RESOLVED" = kernel ] || return 0
    if ! lc_mod_loaded; then
        local KO=""
        for p in "$ROOT/kernel/oxidefs-kmodule-freebsd/build/oxidefs.ko" "$ROOT/kernel/oxidefs-kmodule/oxidefs.ko"; do
            [ -f "$p" ] && KO="$p"
        done
        [ -n "$KO" ] || { printf 'kernel leg: oxidefs.ko missing\n' >&2; exit 1; }
        lc_mod_load "$KO" || { printf 'kernel leg: module load failed\n' >&2; exit 1; }
        LC_KERNEL_LOADED_BY_US=1
    fi
    [ -e /dev/oxidefs ] || { printf 'kernel leg: /dev/oxidefs missing after load\n' >&2; exit 1; }
}
lc_kernel_teardown() {
    [ "$BENCH_RESOLVED" = kernel ] || return 0
    if [ "$LC_KERNEL_LOADED_BY_US" = 1 ]; then
        local ref; ref="$(lc_mod_count)"
        if [ -n "$ref" ] && [ "$ref" -ne 0 ] && [ "$(lc_os)" != FreeBSD ]; then
            printf '  WARN  oxidefs module refcount %s at teardown (a live /dev/oxidefs fd?)\n' "$ref"
        fi
        lc_mod_unload || printf '  WARN  rmmod oxidefs failed (leaked fd?)\n'
    fi
    LC_KERNEL_LOADED_BY_US=0
}

# ── the backend → resolved-driver map (the suite's LC_RESOLVED_DRIVER) ──
# zfs               → BACKEND=zfs (the C cell; no driver)
# oxide-fuse        → BACKEND=oxide, LC_RESOLVED_DRIVER=fuse
# oxide-kernel      → BACKEND=oxide, LC_RESOLVED_DRIVER=kernel
# oxide-fuse-driver → BACKEND=oxide, LC_RESOLVED_DRIVER=fusefull
# freebsd-kmod      → BACKEND=oxide, LC_RESOLVED_DRIVER=kernel (FreeBSD verbs)
# freebsd-fuse      → BACKEND=oxide, LC_RESOLVED_DRIVER=fusefull (on FreeBSD)
bench_resolved_driver() { # <backend> → fuse|fusefull|kernel|""
    case "$1" in
        zfs)               printf '' ;;
        oxide-fuse)        printf fuse ;;
        oxide-kernel)      printf kernel ;;
        oxide-fuse-driver) printf fusefull ;;
        freebsd-kmod)      printf kernel ;;
        freebsd-fuse)      printf fusefull ;;
    esac
}

# ── a benchmark iteration (one repeat) of one cell ───────────────────────
bench_iteration() { # <backend> <vdev> <feature>
    local backend="$1" vdev="$2" feature="$3"
    local resolved; resolved="$(bench_resolved_driver "$backend")"
    BENCH_RESOLVED="$resolved"
    export BENCH_RESOLVED
    case "$resolved" in
        '')        LC_RESOLVED_DRIVER=fuse ;;      # the lib default
        kernel)
            LC_KERNEL_DEV="${LC_KERNEL_DEV:-/dev/oxidefs}"
            export LC_KERNEL_DEV
            LC_RESOLVED_DRIVER=kernel ;;
        fusefull) LC_RESOLVED_DRIVER=fusefull ;;
        fuse)     LC_RESOLVED_DRIVER=fuse ;;
    esac
    export LC_RESOLVED_DRIVER
    # The lib's oxide runners + the kernel rc99 contract key off these.
    # freebsd-kmod runs the same kernel leg (the suite's --driver=freebsd
    # resolves to kernel on a host with the module — the verbs above are
    # already the FreeBSD kld form when lc_os is FreeBSD).
    [ "$resolved" = kernel ] && lc_kernel_preflight
    # WORK is the driver's STATIC dir (the cell dir is rm -rf'd by
    # run_cell's teardown — WORK must not live inside it; the ops' temp
    # files are small + re-created, so a shared static dir is safe — the
    # cells run sequentially).
    mkdir -p "$WORK" 2>/dev/null || true
    export WORK
    run_cell "$backend" "$vdev" "$feature"
    rc=$?
    [ "$resolved" = kernel ] && lc_kernel_teardown
    return "$rc"
}

# ── the matrix ───────────────────────────────────────────────────────────
FAIL_CELLS=0
printf '== bench-lifecycle: %s vdev × %s feature × backends %s (repeat=%s) ==\n' \
    "${#VDEV_TYPES[@]}" "${#FEATURES[@]}" \
    "$(printf '%s ' "${BACKENDS[@]%%:*}")" "$LC_REPEAT"
for backend_row in "${BACKENDS[@]}"; do
    backend="${backend_row%%:*}"
    avail="${backend_row##*:}"
    if [ "$avail" != 1 ]; then
        printf 'backend %-18s → SKIP (not available on this host: %s)\n' "$backend" \
            "$(case "$backend" in
                 zfs) printf 'no zpool/zfs' ;;
                 oxide-fuse) printf 'ofs/opool not built (make build)' ;;
                 oxide-kernel) printf 'oxidefs.ko not loadable on this host' ;;
                 oxide-fuse-driver) printf '/dev/fuse, fuse3, or oxidefsd missing' ;;
                 freebsd-kmod) printf 'not a FreeBSD host / the FreeBSD .ko is not built' ;;
                 freebsd-fuse) printf 'not a FreeBSD host / oxidefsd not built' ;;
               esac)"
        # Placeholder SKIP rows so the table renders the backend (all
        # columns SKIP) rather than dropping it — the freebsd rows exist
        # so the table is complete + ready the moment the bench runs on
        # a FreeBSD host. One synthetic row per (vdev, feature); the
        # renderer shows every column SKIP for the backend.
        local note vv ff
        case "$backend" in
            freebsd-kmod) note='FreeBSD kernel module (FreeBSD-only backend)' ;;
            freebsd-fuse) note='FreeBSD FUSE driver (FreeBSD-only backend)' ;;
            *)            note='not available on this host' ;;
        esac
        for vv in "${VDEV_TYPES[@]}"; do
            for ff in "${FEATURES[@]}"; do
                printf '%s\t%s\t%s\t__unavailable__\tSKIP\t\t%s\n' \
                    "$backend" "$vv" "$ff" "$note" >> "$RESULTS_DIR/bench_ops.tsv"
            done
        done
        continue
    fi
    for vdev in "${VDEV_TYPES[@]}"; do
        for feature in "${FEATURES[@]}"; do
            # R repeats; the median is the statistic.
            rc=0
            for r in $(seq 1 "$LC_REPEAT"); do
                bench_iteration "$backend" "$vdev" "$feature" || rc=$?
            done
            [ "$rc" -ne 0 ] && FAIL_CELLS=$((FAIL_CELLS + 1))
        done
    done
done

# ── the table (columns = iterations, rows = backends) ────────────────────
# bench_table.py renders it from bench_ops.tsv: one block per
# (vdev, feature); the cell = `STATUS median-ms` (the worst status over
# the repeats — FAIL > SKIP > PASS — + the median over the timed repeats);
# `–` = the op is not in that vdev's tail (single: attach/scrub;
# redundant: corrupt_rebuild) or was never reached (the pass stopped at
# an earlier FAIL).
python3 "$HERE/bench_table.py" "$RESULTS_DIR/bench_ops.tsv" tsv > "$RESULTS_DIR/bench_table.tsv"
python3 "$HERE/bench_table.py" "$RESULTS_DIR/bench_ops.tsv" md > "$RESULTS_DIR/bench_table.md"


# ── roll-up ──────────────────────────────────────────────────────────────
printf '\n== bench results (%s) ==\n' "$RESULTS_DIR"
printf '   bench_ops.tsv    raw per-op records (status + ms)\n'
printf '   bench_table.tsv  rows=backends columns=iterations (one block per vdev×feature)\n'
printf '   bench_table.md   the same, Markdown\n'
printf '   (KEEP=1: pass --keep to retain the cell work dirs)\n'
[ "$FAIL_CELLS" -eq 0 ] || printf 'FAILURES: %s cell(s) — see bench_ops.tsv FAIL rows\n' "$FAIL_CELLS"
[ "$FAIL_CELLS" -eq 0 ]
