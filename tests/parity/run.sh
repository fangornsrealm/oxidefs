#!/usr/bin/env bash
# D01–D11 parity driver — PLAN_integration_test_harness.md §3.
#
#   make parity                  both backends (zfs, then oxide)
#   make parity BACKEND=oxide    a single backend
#   make parity interop=1        also run the interop section (last; §3)
#   make parity cross=1          also run the cross section (last; §3)
#                                 — implies BACKEND=both; the X01–X05 cross
#                                 rows are documented SKIPs (K8a / K6-13)
#
# BACKEND=zfs  → ZPOOL=zpool ZFS=zfs over a root-owned loop device
# BACKEND=oxide → ZPOOL=opool ZFS=ofs in engine mode (OFS_ROOT workdir)
#
# Results land in tests/parity/results/; exits non-zero on the first red.
set -u

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
RESULTS="$HERE/results"
WORK="$RESULTS/work"
POOL="${POOL:-paritytank}"
mkdir -p "$WORK"
: > "$RESULTS/FAILURES"
: > "$RESULTS/summary.tsv"

# ── arguments ────────────────────────────────────────────────────────────
BACKENDS="both"
INTEROP=0
CROSS=0
while [ $# -gt 0 ]; do
    case "$1" in
        --backend=*) BACKENDS="${1#--backend=}" ;;
        BACKEND=*)   BACKENDS="${1#BACKEND=}" ;;
        --interop)   INTEROP=1 ;;
        interop=1)   INTEROP=1 ;;
        --cross)     CROSS=1 ;;
        cross=1)     CROSS=1 ;;
        *) printf 'unknown argument: %s\n' "$1" >&2; exit 2 ;;
    esac
    shift
done
# The cross section exercises both backends — it implies BACKEND=both.
if [ "$CROSS" = 1 ]; then BACKENDS=both; fi
case "$BACKENDS" in zfs|oxide|both) ;; *) printf 'BACKEND must be zfs, oxide, or both (got %s)\n' "$BACKENDS" >&2; exit 2 ;; esac

# ── root (the zfs backend) ───────────────────────────────────────────────
if [ "$(id -u)" -eq 0 ]; then
    SUDO=()
else
    SUDO_BIN="$(command -v sudo || true)"
    [ -n "$SUDO_BIN" ] || { printf 'root required for the zfs backend (no sudo)\n' >&2; exit 1; }
    SUDO=("$SUDO_BIN")
fi

# ── binaries ─────────────────────────────────────────────────────────────
if [ ! -x "$ROOT/target/debug/ofs" ] || [ ! -x "$ROOT/target/debug/opool" ]; then
    printf 'building ofs + opool ...\n'
    (cd "$ROOT" && cargo build -p ofs -p opool) || exit 1
fi
BIN="$ROOT/target/debug"
export BIN POOL WORK ALTROOT OFS_ROOT_DIR

# ── shared reference payloads (the D04 data; identical for both backends)
head -c 4096 /dev/urandom > "$WORK/ref4k.bin"
head -c 2048 /dev/urandom > "$WORK/ref2k.bin"
{ head -c 4096 /dev/zero; cat "$WORK/ref2k.bin"; } > "$WORK/sparse-ref-6k.bin"
{ head -c 4096 /dev/zero; cat "$WORK/ref2k.bin"; head -c $((1048576 - 6144)) /dev/zero; } > "$WORK/sparse-ref-1m.bin"

# ── teardown state (the EXIT trap covers every path) ─────────────────────
LO_DEV=""
ALTROOT="$WORK/altroot"
OFS_ROOT_DIR="$WORK/ofs-root"
VDEV_FILE="$WORK/vdev.img"
ZFS_POOL_CREATED=0

cleanup() {
    if [ -n "$LO_DEV" ]; then "${SUDO[@]}" losetup -d "$LO_DEV" 2>/dev/null || true; fi
    if [ "$ZFS_POOL_CREATED" = 1 ]; then
        "${SUDO[@]}" zfs unmount -a "$POOL" 2>/dev/null || true
        "${SUDO[@]}" zfs destroy -r "$POOL/data" 2>/dev/null || true
        "${SUDO[@]}" zpool destroy "$POOL" 2>/dev/null || true
    fi
    rm -rf "$OFS_ROOT_DIR" 2>/dev/null || true
    rm -f "$VDEV_FILE" 2>/dev/null || true
    rm -rf "$ALTROOT" 2>/dev/null || true
}
trap cleanup EXIT

record() { # backend testid status
    printf '%s\t%s\t%s\n' "$1" "$2" "$3" >> "$RESULTS/summary.tsv"
}

run_d() { # backend testid script
    local backend="$1" testid="$2" script="$3"
    if SUDO_CMD="${SUDO[*]:-}" BACKEND="$backend" bash "$HERE/$script"; then
        record "$backend" "$testid" PASS
    else
        record "$backend" "$testid" FAIL
        exit 1 # first red (harness §3)
    fi
}

run_x() { # backend testid script — X rows may self-SKIP (exit 99 → SKIP)
    local backend="$1" testid="$2" script="$3" rc=0
    SUDO_CMD="${SUDO[*]:-}" BACKEND="$backend" bash "$HERE/$script" || rc=$?
    case "$rc" in
        0)  record "$backend" "$testid" PASS ;;
        99) record "$backend" "$testid" SKIP ;; # documented engine/K8a gap
        *)  record "$backend" "$testid" FAIL; exit 1 ;; # first red (harness §3)
    esac
}

# ── BACKEND=zfs (live OpenZFS, root) ────────────────────────────────────
run_zfs_backend() {
    printf '== backend: zfs (live OpenZFS) ==\n'
    command -v zpool >/dev/null 2>&1 || { printf 'zpool not found; BACKEND=zfs needs OpenZFS\n' >&2; exit 1; }
    command -v zfs >/dev/null 2>&1 || { printf 'zfs not found; BACKEND=zfs needs OpenZFS\n' >&2; exit 1; }

    if "${SUDO[@]}" zpool list "$POOL" >/dev/null 2>&1; then
        printf 'pool %s already exists; destroy it first (zpool destroy %s)\n' "$POOL" "$POOL" >&2
        exit 1
    fi

    mkdir -p "$ALTROOT"
    dd if=/dev/zero of="$VDEV_FILE" bs=1M count=64 status=none
    LO_DEV="$("${SUDO[@]}" losetup -f --show "$VDEV_FILE")" || exit 1
    if ! "${SUDO[@]}" zpool create -o altroot="$ALTROOT" "$POOL" "$LO_DEV"; then
        exit 1
    fi
    ZFS_POOL_CREATED=1

    run_d zfs D01 d01_create.sh
    run_d zfs D02 d02_list.sh
    run_d zfs D03 d03_destroy.sh
    run_d zfs D04 d04_mount_io.sh
    run_d zfs D05 d05_rename.sh
    run_d zfs D06 d06_properties.sh
    run_d zfs D07 d07_holds.sh
    run_d zfs D08 d08_allow.sh
    run_d zfs D09 d09_upgrade.sh
    # D10 (userspace/groupspace/projectspace + projid + the quota-property
    # family — P1.7 D10 slices 1–5): the shared set/get pins are
    # byte-identical across backends; the verb/projid/project-quota rows are
    # pinned per branch (d10_userquota.sh carries the documented
    # divergences — the C oracle ships the `project` feature, the engine
    # has no project-quota family).
    run_d zfs D10 d10_userquota.sh
    # D11 (share / unshare — K4 §5.20 CLI parity): every dataset is a legacy
    # share in the MVP (both `sharenfs` / `sharesmb` off) → the explicit `<ds>`
    # form is the C two-line legacy error and the `-a` pass is silent rc 0.
    run_d zfs D11 d11_share_unshare.sh
    run_d zfs S01 s01_snapshot.sh
    run_d zfs S02 s02_clone.sh
    run_d zfs S03 s03_destroy_snap.sh
    run_d zfs S04 s04_holds.sh
    run_d zfs S05 s05_recursive_hold_release.sh
    run_d zfs S06 s06_recursive_snapshot.sh
    run_d zfs S07 s07_defer_destroy.sh
    run_d zfs S08 s08_tag_validation.sh
    # S09 (K5 I1 — snapshot COW acceptance gate, 14.17 §4): modify the
    # origin after a snapshot, then clone — the head sees the new bytes,
    # the clone sees the snapshot's frozen data. run_x: the oxide clone-view
    # half is I2's pending gate (documented SKIP until sync_clone lands).
    run_x zfs S09 s09_cow.sh
    run_x zfs X01 x01_send_recv.sh
    run_x zfs X02 x02_incremental.sh
    run_x zfs X03 x03_raw.sh
    run_x zfs X04 x04_force_resume.sh
    run_x zfs X05 x05_replicate.sh
    # K7-10 (P07–P09): the zfs gate is fully exercised here (no skips).
    # P07A — the A→B scrub-repair half (C→oxide→C; 17_PLAN_K7.md §2.11,
    # K9-G3 resolved): self-skips (run_x) when the C mount is unavailable.
    run_d zfs P07 p07_scrub.sh
    run_x zfs P07A p07ab_scrub.sh
    run_d zfs P08 p08_add.sh
    run_d zfs P09 p09_attach.sh
    printf '== backend: zfs complete ==\n'
}

# ── BACKEND=oxide (engine mode, no root) ────────────────────────────────
run_oxide_backend() {
    printf '== backend: oxide (ZPL engine) ==\n'
    export OFS_ROOT="$OFS_ROOT_DIR"
    if ! "$BIN/opool" create "$POOL" --size 64M; then
        exit 1
    fi

    run_d oxide D01 d01_create.sh
    run_d oxide D02 d02_list.sh
    run_d oxide D03 d03_destroy.sh
    run_d oxide D04 d04_mount_io.sh
    run_d oxide D05 d05_rename.sh
    run_d oxide D06 d06_properties.sh
    run_d oxide D07 d07_holds.sh
    run_d oxide D08 d08_allow.sh
    run_d oxide D09 d09_upgrade.sh
    # D10 — see the zfs-branch note (d10_userquota.sh pins the per-branch
    # verb/projid/project-quota divergences).
    run_d oxide D10 d10_userquota.sh
    # D11 (share / unshare — K4 §5.20 CLI parity) — see the zfs-branch note.
    run_d oxide D11 d11_share_unshare.sh
    run_d oxide S01 s01_snapshot.sh
    run_d oxide S02 s02_clone.sh
    run_d oxide S03 s03_destroy_snap.sh
    run_d oxide S04 s04_holds.sh
    run_d oxide S05 s05_recursive_hold_release.sh
    run_d oxide S06 s06_recursive_snapshot.sh
    run_d oxide S07 s07_defer_destroy.sh
    run_d oxide S08 s08_tag_validation.sh
    # S09 (K5 I1) — see the zfs-branch note: the head-COW half must hold;
    # the clone-view half is I2's documented pending gate (SKIP).
    run_x oxide S09 s09_cow.sh
    run_x oxide X01 x01_send_recv.sh
    run_x oxide X02 x02_incremental.sh
    run_x oxide X03 x03_raw.sh
    run_x oxide X04 x04_force_resume.sh
    run_x oxide X05 x05_replicate.sh
    # K7-10 (P07–P09): P07 now runs the full corruption→repair gate on oxide
    # (the scrub traversal covers MOS + dataset data objsets; the repair is
    # verified from the durable backing file — the `scan:` block is in-memory,
    # K7-D6) → run_d (stop on first red). P08 (add → 2 top-level mirrors) and
    # P09 (attach → mirror + md5 intact) fully pass on oxide → run_d.
    run_d oxide P07 p07_scrub.sh
    run_d oxide P08 p08_add.sh
    run_d oxide P09 p09_attach.sh
    printf '== backend: oxide complete ==\n'
}

# ── interop (X/I tests — last, per harness §3) ──────────────────────────
run_interop() {
    printf '== interop (I01/I02) ==\n'
    # The I tests (harness §2) require both:
    #   (a) on-disk binary compatibility with C ZFS — the DMU/DSL
    #       "not yet ZFS-compatible on-disk" status; the ZPL on-disk layout
    #       is a documented deviation (PLAN_LAYER_08_09_zpl_zvol.md §5/§8);
    #   (b) the kernel-module swap (rmmod/insmod) of the K1 gate.
    # Neither is available in this sandbox → self-skip (documented).
    printf 'SKIP  I01 full interop A->B (K8: C-ZFS on-disk binary compat + kernel module swap)\n'
    printf 'SKIP  I02 full interop B->A (K8: same prerequisite)\n'
    record interop I01 SKIP
    record interop I02 SKIP
}

# ── cross (X01–X04 cross-backend — last, per harness §3) ─────────────────
run_cross() {
    printf '== cross (X01–X04 cross-backend) ==\n'
    # Cross-backend send→receive is not green in either direction.  The DMU
    # stream is wire-compatible (magic / versioninfo / drr layout match C
    # byte-for-byte), but the two ZPL implementations diverge at the dnode
    # / bonus layout (C: MASTER_NODE SA dnode; oxide: plain layout), so
    # neither side can interpret the other's ZPL (the K8a / K6-15 class of
    # gap — 61_PLAN_K6.md §5 "MVP persistence deviation").
    #
    # Live evidence (K6-12 probe, 2026-09-30, scratch pools torn down):
    #   oxide→zfs: `ofs send` rc0 (valid stream) → `zfs receive` rc0
    #               (the dataset is created) but `mount` fails —
    #               "unable to fetch ZFS version for filesystem";
    #   zfs→oxide: `zfs send` rc0 → `ofs receive --target` rc1 —
    #               "cannot receive '<t>': invalid argument".
    printf 'SKIP  X01 cross (oxide->zfs + zfs->oxide): cross-backend ZPL divergence (K8a) — see rationale above\n'
    printf 'SKIP  X02 cross: cross-backend ZPL divergence (K8a) — the same-backend send/receive halves are both implemented now (K6-13)\n'
    printf 'SKIP  X03 cross: cross-backend ZPL divergence (K8a) — the same-backend raw send/receive is implemented now (K6-12)\n'
    printf 'SKIP  X04 cross: cross-backend ZPL divergence (K8a) — the same-backend resume (send -t + receive -s) is implemented now (K6-7/K6-8)\n'
    printf 'SKIP  X05 cross: cross-backend ZPL divergence (K8a) + engine replicate (compound stream) unimplemented (K6-13/K5)\n'
    record cross X01 SKIP
    record cross X02 SKIP
    record cross X03 SKIP
    record cross X04 SKIP
    record cross X05 SKIP
}

# ── go ───────────────────────────────────────────────────────────────────
if [ "$BACKENDS" = zfs ] || [ "$BACKENDS" = both ]; then
    run_zfs_backend
fi
if [ "$BACKENDS" = oxide ] || [ "$BACKENDS" = both ]; then
    run_oxide_backend
fi
if [ "$INTEROP" = 1 ]; then
    run_interop
fi
if [ "$CROSS" = 1 ]; then
    run_cross
fi

printf '\n== parity results (%s) ==\n' "$RESULTS/summary.tsv"
cat "$RESULTS/summary.tsv"
printf 'D01–D11 + S01–S09 + X01–X05 parity: complete (SKIP rows are documented K6-13/K5 / K8a engine gaps; S09's oxide row is K5 I2's pending gate)\n'
