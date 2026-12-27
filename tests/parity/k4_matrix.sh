#!/usr/bin/env bash
# K4 B→A live-C interop matrix — the end-to-end gate for the B→A corruption
# fix: OxideFS creates the pool file (+ children, each via a separate CLI
# process — the `Spa::import` reopen+sync path), then live C zfs 2.4:
#   zpool import -d → zpool status → zfs list → zpool set altroot →
#   zfs mount → 4 MiB dd write/read (cmp) → zfs unmount → zpool destroy.
#
# Three shapes:
#   k4root   root only
#   k4child  two children, created in two CLI invocations (reopen path)
#   k4nest   child + grandchild
#
# A→B (C creates → OxideFS imports) is gated at the end (K9 Work Item C):
# C writes a file → export → oxide `opool import` + `status` ONLINE +
# `ofs list` parity → C re-import + cmp (no clobber by the oxide import).
#
# All C-side commands are `timeout`-bounded. Only k4*-named pools are touched
# (incl. the k4a2b A→B pool); the host's other pools are never touched.
# Teardown on EXIT.
set -u
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
WORK="$HERE/results/work/k4matrix"
ROOTD="$WORK/ofs-root"
BIN="$ROOT/target/debug"
CTIMEOUT=25
VDEV_MB=64
ALT="$WORK/altroot"

rm -rf "$WORK" 2>/dev/null || true; mkdir -p "$WORK" "$ROOTD" "$ALT"
export OFS_ROOT="$ROOTD"

if [ "$(id -u)" -eq 0 ]; then
    SUDO=()
else
    SUDO_BIN="$(command -v sudo 2>/dev/null || command -v doas 2>/dev/null || true)"
    [ -n "$SUDO_BIN" ] || { printf 'root required (no sudo or doas on this host)\n' >&2; exit 1; }
    SUDO=("$SUDO_BIN")
fi

PASS=0; FAIL=0; INVALID=0
ok()  { printf '  ok    %s\n' "$*"; PASS=$((PASS+1)); }
bad() { printf '  FAIL  %s\n' "$*"; FAIL=$((FAIL+1)); }
inval() { printf '  INVAL %s\n' "$*"; INVALID=$((INVALID+1)); }
step() { printf '\n── %s\n' "$*"; }
check() { # desc expected actual
    if [ "$3" -eq "$2" ]; then ok "$1 (rc=$2)"; else bad "$1: expected rc=$2, got rc=$3"; fi
}

CURRENT=""
teardown() {
    # Every step bounded: a wedged (D-state) zpool must never hang the EXIT
    # trap (a D-state child ignores SIGKILL and any blocking wait hangs).
    if [ -n "$CURRENT" ]; then
        run_bounded 15 zpool destroy -f "$CURRENT"
        if [ "$RUNB_RC" -ne 0 ]; then
            printf '  (teardown) zpool destroy %s: rc=%d\n' "$CURRENT" "$RUNB_RC"
            [ -n "$RUNB_OUT" ] && printf '%s\n' "$RUNB_OUT" | sed 's/^/    /'
        fi
    fi
    # A→B pool (if a mid-run abort left it imported in C). Named k4a2b so the
    # teardown can never collide with a real host pool named a2b.
    run_bounded 15 zpool destroy -f k4a2b || true
    # Scope the unmount to the matrix's altroot — `zfs unmount -a` would also
    # unmount the host's own datasets (e.g. cctrl), which this harness must
    # never touch.
    run_bounded 15 umount -R "$ALT" || true
}
trap teardown EXIT

# ═══ bounded execution of C-side commands ═══
# run_bounded <secs> <cmd...> — run a command without ever letting it block
# the harness. It defends against both failure modes of the 2026-09-27
# kernel wedge:
#   - a $(...) pipe held open by an orphaned grandchild blocks command
#     substitution forever → capture to a temp file (redirect), never a pipe;
#   - a child wedged in an unkillable D-state (the txg_sync panic): SIGKILL
#     does not land and ANY blocking wait(2) hangs forever — this includes
#     `timeout`'s own waitpid. So the child is launched detached, polled
#     against a deadline, and on expiry the direct child is killed WITHOUT
#     being reaped; the wedged task is left for a reboot.
#
# Results in RUNB_RC (the child's rc; 124 = timed out) and RUNB_OUT (output).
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
        # Still visible: either a zombie (wait returns the real rc instantly)
        # or a live/wedged child (kill best-effort, do NOT wait on it).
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

# c <cmd...> — C-side command, timeout-bounded; prints output on failure.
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

# ══════════════════ ZFS mount capability preflight (G2) ══════════════════
# In a session where the ZFS VFS is unreachable (no zfs kstat, no zfsd),
# `zfs mount` is unreliable — it can return rc=0 while the dataset never
# mounts, the mountpoint directory still gets created, and dd/cmp round-trips
# land on the *underlying* filesystem (the ext4 stub). Those PASSes prove
# nothing about ZFS interop. Verify the capability with a scratch pool (a
# real `zfs`-typed mount + a clean unmount); when it is absent, the
# mount-dependent gates below report INVAL — not PASS (false positive) and
# not FAIL (not a product regression).
ZFS_MOUNT_OK=1
zfs_mount_capability() {
    local img="$WORK/zzcap.img"
    local alt="$WORK/zzcap-mp"
    local ds="$alt/zzcap/ds"
    local rc=0
    # The zfs kstat: /proc/fs/zfs on illumos, /proc/spl/kstat/zfs on Linux.
    # (Linux has no /proc/fs/zfs — accept the SPL path too, else the preflight
    # reports ZFS unavailable even though mounting works.)
    [ -d /proc/fs/zfs ] || [ -d /proc/spl/kstat/zfs ] || rc=1
    if [ "$rc" -eq 0 ]; then
        # 64M: this ZFS build enforces a 64M minimum vdev size ("one or more
        # devices is less than the minimum size (64M)"), so a 32M scratch vdev
        # makes pool create fail and the capability probe false-negative
        # (reporting ZFS mount unavailable when it is in fact available).
        dd if=/dev/zero of="$img" bs=1M count=64 status=none
        run_bounded "$CTIMEOUT" zpool create -o "altroot=$alt" zzcap "$img" || rc=1
    fi
    if [ "$rc" -eq 0 ]; then
        run_bounded "$CTIMEOUT" zfs create zzcap/ds || rc=1
        # The dataset is auto-mounted at create time, so a naive `zfs mount`
        # returns rc=1 "filesystem already mounted" and this probe false-negatives
        # (reporting ZFS mount unavailable when it is in fact available). Unmount
        # best-effort first so the explicit mount below is deterministic — the
        # same pattern the parity-algs harness (alg_matrix.sh) uses.
        run_bounded "$CTIMEOUT" zfs unmount zzcap/ds || true
        run_bounded "$CTIMEOUT" zfs mount zzcap/ds || rc=1
        # A genuine ZFS mount, not the underlying filesystem's stub dir.
        if [ "$rc" -eq 0 ] && [ "$(stat -f -c %T "$ds" 2>/dev/null)" != "zfs" ]; then
            rc=1
        fi
        # A clean unmount proves the dataset was really mounted.
        if [ "$rc" -eq 0 ]; then
            run_bounded "$CTIMEOUT" zfs unmount zzcap/ds || rc=1
        fi
        run_bounded "$CTIMEOUT" zpool destroy -f zzcap || true
    fi
    rm -f "$img"
    rm -rf "$alt"
    if [ "$rc" -eq 0 ]; then
        ZFS_MOUNT_OK=1
        return 0
    fi
    ZFS_MOUNT_OK=0
    return 1
}

zfs_mount_capability
if [ "$ZFS_MOUNT_OK" -eq 1 ]; then
    echo "  (preflight) ZFS mount capability: OK — the I/O gates below are valid"
else
    echo "  (preflight) ZFS mount capability: UNAVAILABLE (no zfs kstat —"
    echo "              /proc/fs/zfs and /proc/spl/kstat/zfs — or scratch"
    echo "              mount failed) — mount-dependent gates report"
    echo "              INVAL, not PASS/FAIL; re-run when the zfs VFS is up"
fi

# ══════════════════ B→A: one matrix case ══════════════════
# run_case <poolname> <childspec...>
run_case() {
    local name="$1"; shift
    local vdev="$WORK/$name.img"
    local out rc
    CURRENT="$name"

    step "$name: oxide side — opool create + ofs create"
    dd if=/dev/zero of="$vdev" bs=1M count="$VDEV_MB" status=none
    out="$(timeout 30 "$BIN/opool" create "$name" "$vdev" 2>&1)"; rc=$?
    [ -n "$out" ] && printf '%s\n' "$out" | sed 's/^/    /'
    check "opool create $name" 0 "$rc"
    for spec in "$@"; do
        out="$(timeout 30 "$BIN/ofs" create "$name/$spec" 2>&1)"; rc=$?
        [ -n "$out" ] && printf '%s\n' "$out" | sed 's/^/    /'
        check "ofs create $name/$spec" 0 "$rc"
    done
    out="$(timeout 30 "$BIN/ofs" list 2>&1)"
    printf '%s\n' "$out" | sed 's/^/    ofs list: /'
    for spec in "$@"; do
        case "$out" in
            *"$name/$spec"*) ok "oxide list shows $name/$spec" ;;
            *) bad "oxide list missing $name/$spec" ;;
        esac
    done

    step "$name: C side — zpool import -d (altroot at import)"
    c zpool import -d "$WORK" -o "altroot=$ALT" "$name"; check "zpool import $name" 0 "$?"
    c_show zpool status "$name"; check "zpool status $name" 0 "$?"

    step "$name: C zfs list"
    out="$("${SUDO[@]}" timeout "$CTIMEOUT" zfs list 2>&1)"
    case "$out" in
        *"$name"*) ok "C zfs list shows $name" ;;
        *) bad "C zfs list missing $name"; printf '%s\n' "$out" | sed 's/^/    /' ;;
    esac
    for spec in "$@"; do
        case "$out" in
            *"$name/$spec"*) ok "C zfs list shows $name/$spec" ;;
            *) bad "C zfs list missing $name/$spec" ;;
        esac
    done

    step "$name: C altroot + mount + I/O"
    out="$("${SUDO[@]}" timeout "$CTIMEOUT" zpool get altroot "$name" 2>&1)"
    case "$out" in
        *"$ALT"*) ok "altroot is $ALT" ;;
        *) bad "altroot not set"; printf '%s\n' "$out" | sed 's/^/    /' ;;
    esac
    local dsname="$name"
    if [ $# -gt 0 ]; then dsname="$name/${@: -1}"; fi
    local mp="$ALT/$dsname"
    if [ "$ZFS_MOUNT_OK" -eq 1 ]; then
        # C auto-mounts datasets at import, so a bare `zfs mount` on an
        # already-mounted dataset returns rc=1 "filesystem already mounted" — a
        # false failure (the dataset IS a genuine ZFS mount). Only run the
        # explicit mount when the mountpoint is not already a zfs-typed mount;
        # otherwise accept the auto-mount. (The genuine-ZFS assertion below
        # still gates any I/O.)
        local fstype0
        fstype0="$(stat -f -c %T "$mp" 2>/dev/null)"
        if [ "$fstype0" = "zfs" ]; then
            ok "zfs mount $dsname (already auto-mounted at import, fstype=zfs)"
        else
            c_show zfs mount "$dsname"; check "zfs mount $dsname" 0 "$?"
        fi
        # The mount must be a GENUINE ZFS mount (fstype == zfs) before any I/O:
        # if C's mount fails, the mountpoint dir is a plain ext4/tmpfs stub and
        # running dd/cmp there would "pass" on the underlying filesystem and
        # prove nothing about ZFS interop. So assert a real ZFS mount; if it is
        # not one, report the I/O as skipped (honest). (Defect #3 — the missing
        # ZPL object set — is fixed and live-validated, 42_PLAN_K9.md §3.9; a
        # mount failure here now indicates a NEW defect.)
        local fstype
        fstype="$(stat -f -c %T "$mp" 2>/dev/null)"
        if [ "$fstype" = "zfs" ]; then
            ok "genuine ZFS mount at $mp (fstype=zfs)"
            # 4 MiB write + read roundtrip on the deepest dataset.
            local ref="$WORK/$name.ref" readback="$WORK/$name.read"
            dd if=/dev/urandom of="$ref" bs=1M count=4 status=none
            c sh -c "dd if=$ref of=$mp/io.bin bs=1M count=4 status=none"
            check "write 4 MiB to $mp" 0 "$?"
            c sh -c "dd if=$mp/io.bin of=$readback bs=1M count=4 status=none"
            check "read 4 MiB from $mp" 0 "$?"
            cmp -s "$ref" "$readback"; check "cmp roundtrip ($mp)" 0 "$?"
        else
            inval "I/O roundtrip on $mp SKIPPED: not a genuine ZFS mount (fstype='${fstype:-none}') — dd/cmp here would land on the underlying filesystem and prove nothing about ZFS interop (the C mount above failed — Defect #3's ZPL gap is fixed, 42_PLAN_K9.md §3.9, so this is a NEW defect to diagnose)"
        fi
    else
        inval "zfs mount $dsname (ZFS mount unavailable)"
        inval "write/read/cmp 4 MiB roundtrip on $mp (would land on the ext4 stub)"
    fi

    step "$name: C teardown — unmount + destroy"
    if [ "$ZFS_MOUNT_OK" -eq 1 ]; then
        # Best-effort: the dataset may not be mounted (the C mount above can fail
        # on an OxideFS-created dataset). A failed unmount here is expected, not a
        # regression — the honest gate above already reported the mount result.
        c zfs unmount "$name" 2>/dev/null || true
    fi
    c zpool destroy "$name"; check "zpool destroy $name" 0 "$?"
    out="$(timeout 30 "$BIN/opool" destroy "$name" 2>&1)"; rc=$?
    [ -n "$out" ] && printf '%s\n' "$out" | sed 's/^/    /'
    check "opool destroy $name" 0 "$rc"
    CURRENT=""
}

# ══════════════════ the matrix ══════════════════
# K4_A2B_ONLY=1 runs just the A→B gate (I4) and skips the B→A matrix — for a
# focused supervised run of the A→B write leg (each B→A case is its own
# hazardous C import/destroy cycle, not needed to prove I4).
if [ -z "${K4_A2B_ONLY:-}" ]; then
    step "k4root: root-only pool"
    run_case k4root
    step "k4child: pool + two children (two CLI invocations)"
    run_case k4child data b
    step "k4nest: pool + child + grandchild"
    run_case k4nest data data/nested
fi

# ══════════════════ A→B (gate; K9 Work Item C) ══════════════════
step "A→B: C creates → oxide imports (K9 Work Item C gate)"
# k4a2b, not a2b: the harness's other pools are k4root/k4child/k4nest. A bare
# a2b collides with a real host pool of that name (e.g. the user's forensic a2b)
# — which this run would otherwise create a dataset in and export.
A2B=k4a2b
V="$WORK/$A2B.img"
dd if=/dev/zero of="$V" bs=1M count="$VDEV_MB" status=none
c zpool create -o "altroot=$ALT" "$A2B" "$V"; check "zpool create $A2B" 0 "$?"
c zfs create "$A2B/data"; check "zfs create $A2B/data" 0 "$?"
echo hello-from-c > "$WORK/$A2B.probe.exp"
if [ "$ZFS_MOUNT_OK" -eq 1 ]; then
    c sh -c "echo hello-from-c > $ALT/$A2B/data/probe.txt"
    check "C write $A2B/data/probe.txt" 0 "$?"
    c sh -c "cmp -s $WORK/$A2B.probe.exp $ALT/$A2B/data/probe.txt"
    check "C cmp probe.txt" 0 "$?"
    c zfs unmount "$A2B"; check "zfs unmount $A2B" 0 "$?"
else
    inval "C write $A2B/data/probe.txt via mount (ZFS mount unavailable)"
    inval "C cmp probe.txt (ZFS mount unavailable)"
    inval "zfs unmount $A2B (ZFS mount unavailable)"
fi
c zpool export "$A2B"; check "zpool export $A2B" 0 "$?"

step "A→B: oxide import + status + list"
out="$(timeout 30 "$BIN/opool" import "$A2B" -d "$WORK" 2>&1)"; rc=$?
[ -n "$out" ] && printf '%s\n' "$out" | sed 's/^/    /'
check "opool import $A2B" 0 "$rc"
out="$(timeout 30 "$BIN/opool" status "$A2B" 2>&1)"
case "$out" in
    *ONLINE*) ok "opool status $A2B ONLINE" ;;
    *) bad "opool status $A2B not ONLINE"; printf '%s\n' "$out" | sed 's/^/    /' ;;
esac
out="$(timeout 30 "$BIN/ofs" list 2>&1)"
printf '%s\n' "$out" | sed 's/^/    ofs list: /'
case "$out" in
    *"$A2B/data"*) ok "oxide list shows $A2B/data" ;;
    *) bad "oxide list missing $A2B/data" ;;
esac

step "A→B: oxide writes into the C dataset (G3.3 data plane)"
# G3.3 landed: the in-pool data plane (zpl_mount_in_pool + ofs fs routing)
# writes a znode + file into the C-created dataset k4a2b/data. `ofs fs` commits
# the mount after each op (adopt the superblock into the pool + spa sync, so
# the write is C-visible and re-importable — ZplMount::commit), so no separate
# `opool sync` is needed here.
OXB="$WORK/$A2B.oxide.exp"
echo oxide-from-b-0123456789-oxide-from-b-0123456789 > "$OXB"
out="$(timeout 30 "$BIN/ofs" fs create "$A2B/data" oxide-probe 2>&1)"; rc=$?
[ -n "$out" ] && printf '%s\n' "$out" | sed 's/^/    /'
check "ofs fs create $A2B/data/oxide-probe" 0 "$rc"
# --file (byte-exact std::fs::read), not --data "$(cat ...)" — command
# substitution strips the trailing newline and the cmp below would then
# mismatch by 1 byte.
out="$(timeout 30 "$BIN/ofs" fs write "$A2B/data" oxide-probe --file "$OXB" 2>&1)"; rc=$?
[ -n "$out" ] && printf '%s\n' "$out" | sed 's/^/    /'
check "ofs fs write $A2B/data/oxide-probe" 0 "$rc"

step "A→B: no clobber — C re-imports the pool oxide just opened"
c zpool import -d "$WORK" -o "altroot=$ALT" "$A2B"; check "C re-import $A2B" 0 "$?"
if [ "$ZFS_MOUNT_OK" -eq 1 ]; then
    # C auto-mounts the datasets on import; unmount (if present) so the
    # mount step is deterministic either way.
    run_bounded 15 zfs unmount "$A2B/data" || true
    c zfs mount "$A2B/data"; check "C mount $A2B/data" 0 "$?"
    c sh -c "cmp -s $WORK/$A2B.probe.exp $ALT/$A2B/data/probe.txt"
    check "C cmp probe.txt after oxide import" 0 "$?"
    # A→B write leg (G3.3): C reads the file oxide just wrote into this
    # dataset — the core I4 assertion (oxide's A→B data write is C-visible).
    c sh -c "cmp -s $OXB $ALT/$A2B/data/oxide-probe"
    check "C cmp oxide-probe (oxide → C)" 0 "$?"
    # Both directions: oxide reads the file C originally wrote (A→B read),
    # proving the in-pool mount reads C's data through the C bonus layout.
    # Capture to a file (run_case's readback pattern) — `$(...)` strips the
    # trailing newline and the byte-exact cmp would then mismatch by 1 byte.
    OXR="$WORK/$A2B.probe.actual"
    timeout 30 "$BIN/ofs" fs read "$A2B/data" probe.txt >"$OXR" 2>"$WORK/$A2B.read.log"; rc=$?
    [ -s "$WORK/$A2B.read.log" ] && printf '%s\n' "$(cat "$WORK/$A2B.read.log")" | sed 's/^/    /'
    if [ "$rc" -eq 0 ] && cmp -s "$OXR" "$WORK/$A2B.probe.exp"; then
        ok "oxide reads C's probe.txt (C → oxide) (rc=0)"
    else
        bad "oxide reads C's probe.txt (C → oxide): rc=$rc, content mismatch"
    fi
else
    inval "C mount $A2B/data + cmp probe.txt after oxide import (ZFS mount unavailable)"
    inval "C cmp oxide-probe (oxide → C) (ZFS mount unavailable)"
    OXR="$WORK/$A2B.probe.actual"
    timeout 30 "$BIN/ofs" fs read "$A2B/data" probe.txt >"$OXR" 2>"$WORK/$A2B.read.log"; rc=$?
    [ -s "$WORK/$A2B.read.log" ] && printf '%s\n' "$(cat "$WORK/$A2B.read.log")" | sed 's/^/    /'
    if [ "$rc" -eq 0 ] && cmp -s "$OXR" "$WORK/$A2B.probe.exp"; then
        ok "oxide reads C's probe.txt (C → oxide) (rc=0)"
    else
        bad "oxide reads C's probe.txt (C → oxide): rc=$rc, content mismatch"
    fi
fi

# A→B cleanup.  The full A→B write path is now green end-to-end: **create**
# (G3.1) + **data-write** (G3.3) + **free/destroy-in-C-form** (G3.2) — the
# data-write is exercised live above (oxide writes k4a2b/data/oxide-probe, C
# reads it back, oxide reads C's probe.txt — 42 §3.7). Teardown is C-destroy
# + oxide `unregister` (registry-only) — the CLI A→B destroy path is not the
# thing under test.  rc is captured from the command
# itself, never from a `| sed` pipeline (sed's rc is always 0).
step "A→B teardown: C destroys, oxide unregisters"
run_bounded 15 zfs unmount "$A2B/data" || true
c zpool destroy -f "$A2B"; check "C zpool destroy -f $A2B" 0 "$?"
out="$(timeout 30 "$BIN/opool" unregister "$A2B" 2>&1)"; rc=$?
[ -n "$out" ] && printf '%s\n' "$out" | sed 's/^/    /'
check "opool unregister $A2B" 0 "$rc"

printf '\n════════════ K4 MATRIX: %d passed, %d failed, %d invalid (skipped) ════════════\n' "$PASS" "$FAIL" "$INVALID"
if [ "$INVALID" -gt 0 ]; then
    echo "NOTE: $INVALID I/O gate(s) INVAL (skipped) — the 4 MiB round-trips were NOT"
    echo "      verified in this run, so they must NOT be cited as ZFS-interop"
    echo "      evidence. Each is INVAL (not PASS, not FAIL) because one of:"
    echo "        (a) the ZFS VFS was unreachable this session (no zfs kstat / zfsd); or"
    echo "        (b) the dataset is not a GENUINE ZFS mount — C could not mount the"
    echo "            OxideFS-created dataset (Defect #3's ZPL gap is fixed —"
    echo "            42_PLAN_K9.md §3.9 — so this is a NEW defect to diagnose),"
    echo "            and dd/cmp would land on the underlying filesystem anyway."
fi
[ "$FAIL" -eq 0 ]
