#!/usr/bin/env bash
# Defect #4 (deadlist seed parity) — LIVE C validation probe.
#
# The Defect #4 fix (seed key `0` into the root's and `$ORIGIN` head's
# deadlists; leave the origin-snap deadlist an empty ZAP) is implemented and
# unit-tested (774/774 green) but was left unvalidated against live C because
# the earlier repro wedged the kernel (D-state txg_sync). This probe re-validates
# against live OpenZFS 2.4.4:
#
#   k4p3 (root only) : opool create → C import → mount (assert fstype=zfs) →
#                      4 MiB dd/cmp (the PREVIOUSLY-FATAL step) → zfs snapshot
#                      + zfs destroy (exercises dsl_deadlist add_key/clone/
#                      move_bpobj/merge) → teardown.
#   k4p4 (child tree): opool create + ofs create data + data/nested → C import →
#                      mount + fstype=zfs on child + nested → 4 MiB dd/cmp →
#                      zfs snapshot + destroy on the child → teardown.
#
# Why this is believed safe (re-verified in this session against C source):
#   - dsl_deadlist_insert / _insert_bpobj require an entry STRICTLY BELOW the
#     blkptr birth; the seed key 0 is strictly below every birth (>= 1).
#   - the head's ds_prev_snap_txg is 1 (not 0), so snapshot_sync does add_key(1)
#     — no duplicate key 0 — and the merge target keeps its key-0 predecessor.
#
# Safety (2026-09-27 kernel-wedge lessons):
#   - a D-state txg_sync task cannot be SIGKILLed and a soft reboot HANGS; only
#     a HARD power cycle recovers. Every C command is bounded via run_bounded
#     (poll + best-effort KILL, never a blocking wait; output to a file, never
#     a pipe) and we abort on the first D-state task we observe.
#   - on any abort the SCENE IS PRESERVED (no cleanup) + evidence-capture
#     commands are printed; do NOT blind-retry.
#   - only k4p*/k4probe/k4smoke pools are ever touched; cctrl / zzz4 are the
#     host's forensic pools and are NEVER touched.
#   - C enforces a 64 MiB minimum vdev; the image is pre-created (dd 64M).
set -u
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
BIN="$ROOT/target/debug"
EVID="/home/alexander/zfs/k4evidence"
WORK="$HERE/results/work/k4probe_defect4"
ROOTD="$WORK/ofs-root"
ALT="$WORK/altroot"
CTIMEOUT=25
VDEV_MB=64
P3=k4p3            # root-only probe pool
P4=k4p4            # child + nested probe pool
CURRENT=""
SCENE_PRESERVED=0
ZFS_MOUNT_OK=0
FAILS=0

rm -rf "$WORK" 2>/dev/null || true; mkdir -p "$WORK" "$ROOTD" "$ALT"
export OFS_ROOT="$ROOTD"

if [ "$(id -u)" -eq 0 ]; then
    SUDO=()
else
    SUDO_BIN="$(command -v sudo 2>/dev/null || command -v doas 2>/dev/null || true)"
    [ -n "$SUDO_BIN" ] || { printf 'root required (no sudo or doas on this host)\n' >&2; exit 1; }
    SUDO=("$SUDO_BIN")
fi

ok()    { printf '  ok    %s\n' "$*"; }
bad()   { printf '  FAIL  %s\n' "$*"; }
step()  { printf '\n── %s\n' "$*"; }
check() { if [ "$3" -eq "$2" ]; then ok "$1 (rc=$2)"; else bad "$1: expected rc=$2, got rc=$3"; FAILS=$((FAILS+1)); fi; }

# die <reason> — abort, PRESERVE the scene, print evidence capture, exit 99.
die() {
    printf '\n════════ DEFECT #4 PROBE — ABORT ════════\n'
    printf '  reason : %s\n' "${1:-unknown failure}"
    printf '  pool   : %s\n' "${CURRENT:-?}"
    printf '  workdir: %s\n' "$WORK"
    cat <<'EOF'

  The kernel may be wedged (D-state txg_sync — SIGKILL cannot reach it; a
  soft reboot HANGS, only a HARD power cycle recovers). Preserve the scene,
  capture evidence, then hard-reboot. DO NOT blind-retry.

  Evidence capture (from a known-good shell / serial console):
    dmesg -T | sudo tee /home/alexander/zfs/k4evidence/dmesg_wedge_$(date +%H%M%S).txt
    for pid in $(ps -eo pid,stat=,comm | awk '$2 ~ /^D/ {print $1}'); do
        sudo cat /proc/$pid/stack | sudo tee /home/alexander/zfs/k4evidence/stack_${pid}_$(date +%H%M%S).txt
    done
    sudo zpool status | sudo tee /home/alexander/zfs/k4evidence/zpool_wedge.txt
EOF
    SCENE_PRESERVED=1
    exit 99
}

# dstate_check — abort only if a D-state task PERSISTS (a true wedge: the
# txg_sync thread halted in TASK_UNINTERRUPTIBLE by the SPL's CE_PANIC
# recover-panic path — a thread halt, not a deadlock). Benign transient I/O (a dd, a log
# flush, this harness's own setup) shows D-state for milliseconds and clears
# within well under 2s, so a single-sample count would false-positive (it did,
# on the probe's own dd/mkdir). Sample twice ~2s apart and require the SAME
# task to still be in D-state to declare a wedge.
dstate_check() {
    local pids p persisted=
    pids="$(ps -eo pid,stat 2>/dev/null | awk '$2 ~ /^D/ {print $1}' | sort | tr '\n' ' ')"
    [ -z "${pids// /}" ] && return 0
    sleep 2
    for p in $pids; do
        if ps -o stat= -p "$p" 2>/dev/null | tr -d '[:space:]' | grep -q '^D'; then
            persisted="$persisted $p"
        fi
    done
    if [ -n "${persisted// /}" ]; then
        printf '  !! persistent D-state task(s):%s — kernel wedge signature (txg_sync panic)\n' "$persisted"
        die "persistent D-state task(s) — probable kernel wedge after a C step"
    fi
    ok "transient D-state I/O (cleared within 2s) — not a wedge, continuing"
}

# ── bounded C execution (same defense as k4_matrix.sh) ─────────────────────
# A wedged (D-state) child ignores SIGKILL and any blocking wait(2) hangs
# forever (including timeout's own waitpid). Launch detached, poll a deadline,
# and on expiry kill the direct child WITHOUT reaping it; the wedged task is
# left for a reboot. Results in RUNB_RC (124 = timed out) and RUNB_OUT.
run_bounded() {
    local secs="$1"; shift
    local tmp pid deadline rc=124 st
    tmp="$(mktemp)"
    "${SUDO[@]}" timeout "$secs" "$@" >"$tmp" 2>&1 &
    pid=$!
    deadline=$((SECONDS + secs + 5))
    while kill -0 "$pid" 2>/dev/null; do
        [ "$SECONDS" -ge "$deadline" ] && break
        sleep 0.2
    done
    if kill -0 "$pid" 2>/dev/null; then
        st="$(ps -o state= -p "$pid" 2>/dev/null | tr -d '[:space:]')"
        case "$st" in
            Z*) wait "$pid" 2>/dev/null; rc=$? ;;
            *)  kill -KILL "$pid" 2>/dev/null; rc=124 ;;
        esac
    else
        wait "$pid" 2>/dev/null; rc=$?
    fi
    RUNB_RC=$rc
    RUNB_OUT="$(cat "$tmp" 2>/dev/null)"
    rm -f "$tmp"
    return "$RUNB_RC"
}
# c <cmd...> — C-side command, bounded; prints output on failure.
c() {
    run_bounded "$CTIMEOUT" "$@"
    local rc=$RUNB_RC
    if [ "$rc" -ne 0 ]; then
        printf '        (rc=%d)\n' "$rc"
        [ -n "$RUNB_OUT" ] && printf '%s\n' "$RUNB_OUT" | sed 's/^/        /'
    fi
    return "$rc"
}
# c_show <cmd...> — same, but always prints the output.
c_show() {
    run_bounded "$CTIMEOUT" "$@"
    local rc=$RUNB_RC
    [ -n "$RUNB_OUT" ] && printf '%s\n' "$RUNB_OUT" | sed 's/^/    /'
    return "$rc"
}
# o <cmd...> — oxide (userspace) command, bounded by a plain timeout (no D-state risk).
o() {
    local out rc
    out="$(timeout 40 "$@" 2>&1)"
    rc=$?
    [ -n "$out" ] && printf '%s\n' "$out" | sed 's/^/    /'
    return "$rc"
}

# ensure_mounted <dataset> <mountpoint> — confirm a GENUINE ZFS mount (the real
# gate). C auto-mounts a dataset at import (mountpoint already set), so a bare
# `zfs mount` then returns rc=1 "filesystem already mounted" — a false failure
# (the dataset IS mounted). So: if the mountpoint is already a zfs-typed mount,
# that is success; otherwise mount it explicitly and re-check. A non-zfs mount
# (the ext4 stub) is a hard failure (Defect #3 regressed, or a new defect).
ensure_mounted() {
    local ds="$1" mp="$2" fstype
    fstype="$(stat -f -c %T "$mp" 2>/dev/null)"
    if [ "$fstype" = "zfs" ]; then
        ok "$ds is a genuine ZFS mount (fstype=zfs, auto-mounted at import)"
        return 0
    fi
    c zfs mount "$ds"; check "zfs mount $ds" 0 "$?"
    fstype="$(stat -f -c %T "$mp" 2>/dev/null)"
    if [ "$fstype" != "zfs" ]; then
        bad "NOT a genuine ZFS mount after explicit mount (fstype='${fstype:-none}')"
        die "$ds: not a genuine ZFS mount (Defect #3 regressed, or a new defect)"
    fi
    ok "$ds is a genuine ZFS mount (fstype=zfs)"
}

# zfs_mount_capability — definitive ZFS-VFS gate (zzcap scratch pool). A
# `zfs mount` that returns rc=0 on the ext4 stub is a false positive; verify a
# genuine zfs-typed mount + clean unmount. Cleans up zzcap (never cctrl/zzz4).
zfs_mount_capability() {
    local img="$WORK/zzcap.img"
    local alt="$WORK/zzcap-mp"
    local ds="$alt/zzcap/ds"
    local rc=0
    [ -d /proc/fs/zfs ] || [ -d /proc/spl/kstat/zfs ] || rc=1
    if [ "$rc" -eq 0 ]; then
        dd if=/dev/zero of="$img" bs=1M count="$VDEV_MB" status=none
        run_bounded "$CTIMEOUT" zpool create -o "altroot=$alt" zzcap "$img" || rc=1
    fi
    if [ "$rc" -eq 0 ]; then
        run_bounded "$CTIMEOUT" zfs create zzcap/ds || rc=1
        run_bounded "$CTIMEOUT" zfs unmount zzcap/ds || true
        run_bounded "$CTIMEOUT" zfs mount zzcap/ds || rc=1
        if [ "$rc" -eq 0 ] && [ "$(stat -f -c %T "$ds" 2>/dev/null)" != "zfs" ]; then rc=1; fi
        if [ "$rc" -eq 0 ]; then run_bounded "$CTIMEOUT" zfs unmount zzcap/ds || rc=1; fi
        run_bounded "$CTIMEOUT" zpool destroy -f zzcap || true
    fi
    rm -f "$img"; rm -rf "$alt"
    [ "$rc" -eq 0 ]
}

# teardown — bounded cleanup; SKIPPED when the scene is preserved for diagnosis.
teardown() {
    if [ "${SCENE_PRESERVED}" = "1" ]; then
        printf '\n(teardown skipped — scene preserved for diagnosis)\n'
        return 0
    fi
    for n in "$P3" "$P4" k4probe k4smoke; do
        run_bounded 15 zfs unmount "$n" 2>/dev/null || true
        run_bounded 15 zpool destroy -f "$n" || true
        "$BIN/opool" destroy "$n" 2>/dev/null || true
        "$BIN/opool" unregister "$n" 2>/dev/null || true
    done
    run_bounded 15 umount -R "$ALT" 2>/dev/null || true
}
trap teardown EXIT

# ══════════════════ probe: root only ══════════════════
probe_root() {
    CURRENT="$P3"
    local img="$WORK/$P3.img" mp="$ALT/$P3" ref="$WORK/$P3.ref" readb="$WORK/$P3.read" fstype
    step "$P3 — root-only pool (Defect #4: seed key 0 on root + head deadlists)"

    dd if=/dev/zero of="$img" bs=1M count="$VDEV_MB" status=none
    o "$BIN/opool" create "$P3" "$img"; check "opool create $P3" 0 "$?"
    o "$BIN/ofs" list || true

    step "$P3 — C import + status"
    c zpool import -d "$WORK" -o "altroot=$ALT" "$P3"; check "zpool import $P3" 0 "$?"
    c_show zpool status "$P3"; check "zpool status $P3" 0 "$?"
    dstate_check
    c_show zfs list "$P3" || true

    step "$P3 — C mount + fstype + 4 MiB I/O (the previously-fatal step)"
    ensure_mounted "$P3" "$mp"
    dstate_check
    dd if=/dev/urandom of="$ref" bs=1M count=4 status=none
    c sh -c "dd if=$ref of=$mp/io.bin bs=1M count=4 status=none"; check "write 4 MiB to $mp" 0 "$?"
    dstate_check
    c sh -c "dd if=$mp/io.bin of=$readb bs=1M count=4 status=none"; check "read 4 MiB from $mp" 0 "$?"
    dstate_check
    cmp -s "$ref" "$readb"; check "cmp roundtrip ($mp)" 0 "$?"

    step "$P3 — C snapshot + destroy (exercises add_key/clone/move_bpobj/merge)"
    c zfs snapshot "$P3@snap1"; check "zfs snapshot $P3@snap1" 0 "$?"
    dstate_check
    c zfs destroy "$P3@snap1"; check "zfs destroy $P3@snap1" 0 "$?"
    dstate_check
    o "$BIN/ofs" list --snaps || true

    step "$P3 — teardown"
    c zfs unmount "$P3" 2>/dev/null || true
    c zpool destroy "$P3"; check "zpool destroy $P3" 0 "$?"
    o "$BIN/opool" destroy "$P3"; check "opool destroy $P3" 0 "$?"
    "$BIN/opool" unregister "$P3" 2>/dev/null || true
    CURRENT=""
    ok "$P3 root-only probe complete (Defect #4 path exercised + clean)"
}

# ══════════════════ probe: child + nested ══════════════════
probe_child() {
    CURRENT="$P4"
    local img="$WORK/$P4.img" ref="$WORK/$P4.ref" readb="$WORK/$P4.read" fs
    step "$P4 — pool + data + data/nested (Defect #4 on a child dataset)"

    dd if=/dev/zero of="$img" bs=1M count="$VDEV_MB" status=none
    o "$BIN/opool" create "$P4" "$img"; check "opool create $P4" 0 "$?"
    o "$BIN/ofs" create "$P4/data"; check "ofs create $P4/data" 0 "$?"
    o "$BIN/ofs" create "$P4/data/nested"; check "ofs create $P4/data/nested" 0 "$?"
    o "$BIN/ofs" list || true

    step "$P4 — C import + status"
    c zpool import -d "$WORK" -o "altroot=$ALT" "$P4"; check "zpool import $P4" 0 "$?"
    c_show zpool status "$P4"; check "zpool status $P4" 0 "$?"
    dstate_check
    c_show zfs list "$P4" || true

    step "$P4 — C mount (nested + child) + fstype + I/O"
    ensure_mounted "$P4/data/nested" "$ALT/$P4/data/nested"
    dstate_check
    ensure_mounted "$P4/data" "$ALT/$P4/data"
    dstate_check
    dd if=/dev/urandom of="$ref" bs=1M count=4 status=none
    c sh -c "dd if=$ref of=$ALT/$P4/data/nested/io.bin bs=1M count=4 status=none"; check "write 4 MiB to nested" 0 "$?"
    dstate_check
    c sh -c "dd if=$ALT/$P4/data/nested/io.bin of=$readb bs=1M count=4 status=none"; check "read 4 MiB from nested" 0 "$?"
    dstate_check
    cmp -s "$ref" "$readb"; check "cmp roundtrip (nested)" 0 "$?"

    step "$P4 — C snapshot + destroy on the child (data@snap1)"
    c zfs snapshot "$P4/data@snap1"; check "zfs snapshot $P4/data@snap1" 0 "$?"
    dstate_check
    c zfs destroy "$P4/data@snap1"; check "zfs destroy $P4/data@snap1" 0 "$?"
    dstate_check
    o "$BIN/ofs" list --snaps || true

    step "$P4 — teardown"
    c zfs unmount "$P4/data/nested" 2>/dev/null || true
    c zfs unmount "$P4/data" 2>/dev/null || true
    c zpool destroy "$P4"; check "zpool destroy $P4" 0 "$?"
    o "$BIN/opool" destroy "$P4"; check "opool destroy $P4" 0 "$?"
    "$BIN/opool" unregister "$P4" 2>/dev/null || true
    CURRENT=""
    ok "$P4 child+nested probe complete (Defect #4 path exercised + clean)"
}

# ═══════════════════════════════════ main ═══════════════════════════════════
echo "════════ DEFECT #4 — LIVE C VALIDATION PROBE ════════"
echo "  evidence : $EVID"
echo "  workdir  : $WORK"
echo "  pools    : $P3 (root), $P4 (child+nested)   [never touch cctrl/zzz4]"

step "preflight: D-state (wedge) check + C responsiveness"
dstate_check
c_show zpool status || true

step "preflight: ZFS mount capability (zzcap scratch pool)"
if zfs_mount_capability; then
    ZFS_MOUNT_OK=1
    ok "ZFS mount capability: OK — the I/O gates below are valid"
else
    bad "ZFS mount capability: UNAVAILABLE (no zfs kstat, or scratch mount failed)"
    die "ZFS mount capability unavailable — I/O gates would be false-positives"
fi

step "cleanup prior k4p*/k4probe/k4smoke pools (if any)"
for n in "$P3" "$P4" k4probe k4smoke; do
    run_bounded 15 zfs unmount "$n" 2>/dev/null || true
    run_bounded 15 zpool destroy -f "$n" || true
    "$BIN/opool" destroy "$n" 2>/dev/null || true
    "$BIN/opool" unregister "$n" 2>/dev/null || true
done

probe_root
probe_child

echo
echo "  total failed checks: $FAILS"
if [ "$FAILS" -eq 0 ]; then
    echo "════════ DEFECT #4 — C-VALIDATED ════════"
    echo "  root (k4p3) + child+nested (k4p4) + snapshot/destroy all PASS on live C 2.4.4"
    echo "  Next: full matrix  ->  bash tests/parity/k4_matrix.sh"
    echo "        (expect the pre-ZPL-fix 3x zfs mount FAIL + 3x I/O INVAL to flip to PASS)"
    echo "═════════════════════════════════════════════"
else
    echo "════════ DEFECT #4 — PROBE NOT C-VALIDATED ════════"
    echo "  $FAILS check(s) failed — DO NOT treat Defect #4 as validated;"
    echo "  inspect the FAIL lines above, then capture evidence before re-diagnosing."
    echo "═════════════════════════════════════════════"
    exit 1
fi
