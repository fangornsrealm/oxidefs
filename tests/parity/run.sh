#!/usr/bin/env bash
# D01–D11 parity driver — PLAN_integration_test_harness.md §3.
#
#   make parity                  both backends (zfs, then oxide)
#   make parity BACKEND=oxide    a single backend
#   make parity interop=1        also run the interop section (last; §3)
#   make parity cross=1          also run the cross section (last; §3)
#                                 — implies BACKEND=both; the X01–X04 cross
#                                 legs are LIVE both-direction runs (W5.4,
#                                 16.01); X05 (replicate) stays a documented
#                                 SKIP (K6-13)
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
    SUDO_BIN="$(command -v sudo 2>/dev/null || command -v doas 2>/dev/null || true)"
    [ -n "$SUDO_BIN" ] || { printf 'root required for the zfs backend (no sudo/doas)\n' >&2; exit 1; }
    SUDO=("$SUDO_BIN")
    # Bare `sudo ...` in a subscript resolves via the doas shim when the host
    # has doas but not sudo (FreeBSD base).
    if [ -z "$(command -v sudo 2>/dev/null)" ] && [ -n "$(command -v doas 2>/dev/null)" ]; then
        _shim="${TMPDIR:-/tmp}/oxlc-sudoshim-$$"
        mkdir -p "$_shim"
        printf '#!/bin/sh\nexec doas "$@"\n' > "$_shim/sudo"
        chmod +x "$_shim/sudo"
        PATH="$_shim:$PATH"
        export PATH
    fi
fi

# ── binaries ─────────────────────────────────────────────────────────────
# Always (re)build: the CLIs statically link the engine library, so a stale
# `target/debug/ofs` silently runs pre-change engine code (the parity rows
# pass against the wrong build).
(cd "$ROOT" && cargo build -p ofs -p opool) || exit 1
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
    # S09 (K5 I1+I2 — snapshot COW acceptance gate, 14.17 §4): modify the
    # origin after a snapshot, then clone — the head sees the new bytes
    # (I1's COW) and the clone sees the snapshot's frozen data (I2's
    # shared-objset `sync_clone` view).
    run_d zfs S09 s09_cow.sh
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
    # VDEV-8 (plan 63): P10–P13. The zfs gate runs the full C flow
    # (raidz/draid create + scrub-repair, replace + spares, the create
    # refusal surface). P11's draid dspare-activation leg and the B→A
    # interop legs self-SKIP (K9-G3) → run_x (skip-tolerant).
    run_x zfs P10 p10_raidz.sh
    run_x zfs P11 p11_draid.sh
    run_x zfs P12 p12_replace_spare.sh
    run_d zfs P13 p13_refusals.sh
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
    # S09 (K5 I1+I2) — see the zfs-branch note: the head-COW half and the
    # clone's snapshot-view half (the shared-objset model) both hold.
    run_d oxide S09 s09_cow.sh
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
    # VDEV-8 (plan 63): P10–P13, the oxide gate. P10 (raidz data plane) and
    # P13 (the create-refusal surface) pass fully → run_d. P11 (draid data
    # plane + hot-spare) passes → run_d. P12 (replace + spare-in) passes →
    # run_d. (The dspare-activation and B→A interop legs are recorded as
    # documented gaps / SKIPs inside each driver, not a red exit.)
    run_d oxide P10 p10_raidz.sh
    run_d oxide P11 p11_draid.sh
    run_d oxide P12 p12_replace_spare.sh
    run_d oxide P13 p13_refusals.sh
    printf '== backend: oxide complete ==\n'
}

# ── interop (I01/I02 — last, per harness §3) ─────────────────────────────
run_interop() {
    printf '== interop (I01/I02) ==\n'
    # I01 (A→B): the safe primary bar — C creates its own pool, oxide imports
    # it + writes into the C dataset, C re-imports and byte-verifies both
    # directions. The k4_matrix.sh A→B gate (K4_A2B_ONLY=1) IS this flow
    # verbatim (14.04 I4, live-green 18/18, 2026-11-16) and carries the
    # supervised-live-C discipline (timeout-bounded + D-state-defended +
    # teardown-verified). The stale K1 kernel-module-swap prerequisite in the
    # old comment is gone — per the I0 G8 resolution the A→B bar is
    # pure-userspace (the K1 kmod swap was misattributed; 14.18 I0).
    if command -v zpool >/dev/null 2>&1 && command -v zfs >/dev/null 2>&1; then
        if ( cd "$ROOT" && K4_A2B_ONLY=1 bash "$HERE/k4_matrix.sh" ); then
            record interop I01 PASS
        else
            record interop I01 FAIL
            exit 1 # first red (harness §3)
        fi
    else
        printf 'SKIP  I01 A->B (no live C: zpool/zfs missing — re-run on the supervised host)\n'
        record interop I01 SKIP
    fi

    # I02 (B→A): the HAZARD direction — C imports an oxide-built pool, mounts,
    # reads oxide's write back, then C WRITES a file and oxide reads it back
    # (the new half, no prior live evidence — the mirror of the k4 A→B leg's
    # "C reads oxide's write"). A C-import wedge is reboot-only, so this leg
    # is NEVER run in the autonomous pass: it runs only under an explicit
    # I02_LIVE=1 supervised single attempt (the i2a2_live_c.sh discipline —
    # dmesg-guarded, single C pass, timeout-bounded, throwaway SINGLE-TOP
    # pool, teardown verified). Per G8 the autonomous outcome is a documented
    # residual, not a regression.
    if [ "${I02_LIVE:-0}" = 1 ] && command -v zpool >/dev/null 2>&1 && command -v zfs >/dev/null 2>&1; then
        if ( cd "$ROOT" && bash "$HERE/i02_ba_interop.sh" ); then
            record interop I02 PASS
        else
            record interop I02 FAIL
            exit 1 # first red (harness §3)
        fi
    else
        printf 'SKIP  I02 B->A (G8 residual: HAZARD C-import leg — the C-write->oxide-read-back half is new/unproven; run I02_LIVE=1 make parity interop=1 for one supervised attempt)\n'
        record interop I02 SKIP
    fi
}

# ── cross (X01–X05 cross-backend — last, per harness §3) ─────────────────
run_cross() {
    printf '== cross (X01–X04 cross-backend) ==\n'
    # The same-backend X01–X04 legs (the per-backend `run_x` calls above) are
    # green (K6-12/K6-13). The CROSS-backend halves used to be the documented
    # residual (the `SpaPool` send/receive surface gap, tracked out of I4
    # scope — 14.18). W5 closed it (16.01): `SpaPool::send` / `receive`
    # (W5.1/W5.2) + `AnyPool` CLI dispatch (W5.3), so the cross legs are now
    # LIVE both-direction runs (W5.4): each leg drives BOTH backends — C
    # builds the C-shape source pool, oxide imports it and sends (or C sends
    # and oxide receives into the imported pool), and the receiving backend
    # mounts + reads the files back byte-exact (received-state asserts,
    # never stream-byte equality). The oxide side stays C-shape (the spine
    # #3 surface) in both directions; a standalone-source cross leg remains
    # layout-gated by design (the stream carries the source's layout, 16.01
    # §1).
    #
    # The legs run under the HAZARD discipline (xcross_lib.sh — 16.01 §2.4,
    # never relax): single-top throwaway pools, every C op under `timeout
    # 30`, dmesg-guarded (panic/oops/VERIFY/BUG/Call Trace aborts the pass),
    # ONE pass per direction (no retry loops), teardown on the success path
    # only (a failure leaves the streams + cells for forensics).
    if command -v zpool >/dev/null 2>&1 && command -v zfs >/dev/null 2>&1; then
        run_x interop X01 x01_cross.sh
        run_x interop X02 x02_cross.sh
        run_x interop X03 x03_cross.sh
        run_x interop X04 x04_cross.sh
    else
        printf 'SKIP  X01–X04 cross (no live C: zpool/zfs missing — run on the supervised host)\n'
        record interop X01 SKIP
        record interop X02 SKIP
        record interop X03 SKIP
        record interop X04 SKIP
    fi
    # X05: the replicate (compound-stream) half is a DIFFERENT gate — the
    # engine's `ofs send --replicate` refuses honestly (K6-13, an
    # unimplemented compound-stream send); it stays SKIP regardless.
    printf 'SKIP  X05 cross: replicate (compound-stream) send unimplemented (K6-13) — a different gate; the engine refuses honestly\n'
    record interop X05 SKIP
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
printf 'D01–D11 + S01–S09 + X01–X05 parity: complete (SKIP rows are documented K6-13/K5 / K8a engine gaps)\n'
