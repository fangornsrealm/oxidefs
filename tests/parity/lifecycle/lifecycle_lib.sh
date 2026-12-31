#!/usr/bin/env bash
# lifecycle_lib.sh — shared helpers for the full-lifecycle parity suite.
#
# Design + current interop status: README.md in this directory.
#
# Env (set by lifecycle_run.sh before any op runs):
#   BACKEND     oxide | zfs       — the BUILDER backend of the current cell
#   LC_VDEV     single|mirror|raidz1|raidz2|raidz3
#   POOL        the cell's pool name (unique per cell: lc_<vdev>_<builder>)
#   CELL        the cell id (lc_<vdev>_ox / lc_<vdev>_zfs)
#   CELL_DIR    the cell's scratch dir (vdev images, altroot, OFS_ROOT)
#   DEVS        (array) the cell's base vdev leg files (absolute paths)
#   EXTRA_DEVS  (array) the attach/add legs, if any for this vdev type
#   ALTROOT     (zfs) the zfs altroot for the cell
#   OFS_ROOT_DIR (oxide) the engine root for the cell
#   FP_FILE     the cell's fingerprint output file
#   FP_SCRUB    the cell's scrub-event file (appended by scrub_rebuild)
#   SUDO_CMD    (zfs) the sudo command (empty when already root)
#
# Status vocabulary (recorded by the driver into results/summary.tsv):
#   PASS           the cell/row completed green
#   FAIL           a hard failure (recorded in results/FAILURES)
#   SKIP           documented, inapplicable row (harness §3 exit 99)
#   EXPECTED-FAIL  the row asserts a KNOWN current gap (K8a / K9-G3 / the
#                  oxide fs setattr gap) — flips to PASS when the gap closes
#   WEDGE          a C-kernel hang was observed (matrix.sh protocol: the
#                  image set is poisoned, never re-imported)
set -u

LC_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# tests/parity/lifecycle → three levels up is the workspace root.
ROOT="$(cd "$LC_DIR/../../.." && pwd)"
# RESULTS_DIR is overridable (the tests/bench harness sets it before
# sourcing so the bench's recording files + cell dirs land in
# tests/bench/results, not here): the ${:-} keeps the suite default.
RESULTS_DIR="${RESULTS_DIR:-$LC_DIR/results}"
WORK="${CELL_DIR:-$RESULTS_DIR/work}/work"
BIN="$ROOT/target/debug"
CZ_TIMEOUT="${CZ_TIMEOUT:-30}"
mkdir -p "$WORK" 2>/dev/null || true

SUDO=( ${SUDO_CMD:-} )

# ── portable stat/touch (GNU `stat -c` / `touch -d` ↔ BSD `stat -f` /
#    `touch -t`) — the zfs control leg reads modes/mtimes off a live C-ZFS
#    mount; the box is FreeBSD, so these helpers pick the native flags.
lc_stat_mode() {  # octal mode (e.g. 640)
    if stat -c %a "$1" 2>/dev/null; then return; fi
    stat -f %Lp "$1"
}
lc_stat_mtime() {  # epoch mtime
    if stat -c %Y "$1" 2>/dev/null; then return; fi
    stat -f %m "$1"
}
lc_touch_date() {  # set mtime to 2020-01-01 00:00:00 UTC (1577836800)
    if touch -d '2020-01-01 00:00:00 UTC' "$1" 2>/dev/null; then return; fi
    TZ=UTC0 touch -t 202001010000 "$1"
}

# ── driver leg (18_PLAN §4.1 + 19_FUSE_full_driver) ─────────────────────────
# lifecycle_run.sh resolves LC_DRIVER (fuse|fusefull|kernel|freebsd|auto) into
# LC_RESOLVED_DRIVER before any op runs. The default (fuse = the in-process
# engine over /dev/fuse — the full surface, byte-identical to the stepwise /
# features harnesses that source this lib) is the baseline. The extra legs:
#
#   fuse    in-process FUSE engine (the CLI speaks the FUSE wire in-process).
#           THE DEFAULT — the full data + control surface, what worked before.
#   fusefull the FULL FUSE loadable driver (oxidefs-fuse `full` + oxidefsd):
#           the oxide cell's data plane goes through a LIVE /dev/fuse mount
#           (mount_helper → oxidefsd → Zfs engine), so the kernel's FUSE
#           request path (GETATTR/LOOKUP/MKDIR/CREATE/WRITE/READ/RENAME/…)
#           is what's exercised, not the in-process shim. Control plane
#           (pool/dataset/snapshot/…) still runs in-process; the mount is
#           live for the oxide cell's op pass and unmounted (commit) before
#           the fingerprint/interop.
#   kernel  the in-kernel oxidefs.ko module over /dev/oxidefs (the
#           control-plane bar; a CLI 99 ends the op as a documented SKIP).
#   freebsd a working FreeBSD oxidefs kernel-module driver — NOT YET
#           AVAILABLE. On Linux this resolves to a clear SKIP (the option
#           exists so the suite is ready for it the moment the module lands);
#           on FreeBSD it would insmod the module and drive it like `kernel`.
#   auto    prefer the in-process FUSE engine when /dev/fuse is present
#           (the full surface), else the loaded kernel module; never loads it.
LC_RESOLVED_DRIVER="${LC_RESOLVED_DRIVER:-fuse}"
LC_KERNEL_DEV="/dev/oxidefs"
# Full-FUSE-driver leg: the live mountpoint + the daemon/launch helpers.
LC_FUSEFULL_HELPER="$LC_DIR/oxfuser"          # libfuse3 mount helper (fusermount3)
LC_FUSEFULL_DAEMON="$ROOT/target/debug/oxidefsd"

# lc_fusefull_active → 0 iff the oxide cell should take the live-FUSE data plane.
lc_fusefull_active() { [ "${LC_RESOLVED_DRIVER:-}" = fusefull ] && [ "${BACKEND:-}" = oxide ]; }

# lc_fusefull_mp → the live FUSE mountpoint of the current cell ("" if the
# fusefull leg is not active, or no mount is up). The data-plane ops use this
# for POSIX paths (mkdir/cp/mv/chmod/rm/cat) instead of the in-process
# `ofs fs` shim — that is the whole point of the leg: the kernel's FUSE
# request path (GETATTR/LOOKUP/MKDIR/CREATE/WRITE/READ/RENAME/…) is what's
# exercised, not the in-process dispatch.
lc_fusefull_mp() {
    lc_fusefull_active || { printf ''; return 0; }
    cat "$CELL_DIR/fusefull.mp" 2>/dev/null
}

# lc_fusefull_mount <pool/ds> — launch oxidefsd through the mount helper so the
# dataset is a LIVE FUSE mount at $CELL_DIR/fusefull-mp. The daemon runs in its
# own session (it blocks in the FUSE loop for the mount's lifetime); its pid +
# mountpoint are recorded in $CELL_DIR so the umount/teardown can find them.
# The helper does the fusermount3 setuid mount and hands the /dev/fuse fd to
# oxidefsd (FUSE_DEVICE_FD); the daemon then does the FUSE_INIT handshake and
# the full data plane itself.
LC_FUSEFULL_MOUNTED=""
lc_fusefull_mount() { # <pool/ds>
    lc_fusefull_active || return 0
    local ds="$1" mp="$CELL_DIR/fusefull-mp"
    [ -x "$LC_FUSEFULL_HELPER" ] \
        || fail "fusefull leg: mount helper missing (build: gcc -o oxfuser oxfuser.c -lfuse3)"
    [ -x "$LC_FUSEFULL_DAEMON" ] \
        || fail "fusefull leg: daemon missing (build: cargo build -p oxidefsd)"
    # A previous run may have left $mp a DEAD fuse mount ("Transport endpoint
    # is not connected" — the daemon died and the mount was never torn down):
    # fuse_session_mount then fails on the stale superblock. Force-tear it
    # down before mounting fresh.
    if mountpoint -q "$mp" 2>/dev/null; then
        fusermount3 -u "$mp" 2>/dev/null || umount -l "$mp" 2>/dev/null || true
        rmdir "$mp" 2>/dev/null || true
        printf '  fusefull mount: tore down the stale dead mount %s\n' "$mp"
    fi
    mkdir -p "$mp"
    # Detach the daemon into its own session (it owns the fd + the loop).
    setsid "$LC_FUSEFULL_HELPER" "$mp" "$LC_FUSEFULL_DAEMON" \
        --root "$OFS_ROOT_DIR" --dataset "$ds" \
        > "$CELL_DIR/fusefull.log" 2>&1 </dev/null &
    local pid=$!
    printf '%s\n' "$pid"  > "$CELL_DIR/fusefull.pid"
    printf '%s\n' "$mp"   > "$CELL_DIR/fusefull.mp"
    # Wait for the daemon to come up (FUSE_INIT handshake).
    local i
    for i in $(seq 1 60); do
        grep -q "clean disconnect\|FUSE loop terminated" "$CELL_DIR/fusefull.log" 2>/dev/null \
            && fail "fusefull leg: daemon died on mount of $ds: $(tail -3 "$CELL_DIR/fusefull.log" | tr '\n' ' ')"
        kill -0 "$pid" 2>/dev/null || { sleep 0.2; continue; }
        sleep 0.2
        # The mount is up once the daemon survives its startup + a probe works.
        if ls "$mp/" >/dev/null 2>&1; then break; fi
    done
    ls "$mp/" >/dev/null 2>&1 \
        || fail "fusefull leg: mount of $ds did not come up: $(tail -5 "$CELL_DIR/fusefull.log" | tr '\n' ' ')"
    LC_FUSEFULL_MOUNTED="$mp"
    ok "fusefull leg: $ds is a LIVE FUSE mount at $mp"
}

# lc_fusefull_umount — clean unmount (EOF to the daemon → commit path) so the
# dataset's FUSE writes are adopted into the pool, then reap the daemon.
# Idempotent + cell-scoped via the $CELL_DIR files (works across the
# per-op subshells, where the LC_FUSEFULL_MOUNTED env var is unset).
lc_fusefull_umount() {
    local mp pid
    if [ -n "${LC_FUSEFULL_MOUNTED:-}" ]; then
        mp="$LC_FUSEFULL_MOUNTED"
    else
        mp="$(cat "$CELL_DIR/fusefull.mp" 2>/dev/null || true)"
        [ -n "$mp" ] && [ -d "$mp" ] || return 0
    fi
    pid="$(cat "$CELL_DIR/fusefull.pid" 2>/dev/null || true)"
    fusermount3 -u "$mp" 2>/dev/null || umount "$mp" 2>/dev/null || true
    # The daemon exits on the clean disconnect (EOF / ENODEV) after committing.
    if [ -n "$pid" ]; then
        local i
        for i in $(seq 1 60); do kill -0 "$pid" 2>/dev/null || break; sleep 0.2; done
        kill -0 "$pid" 2>/dev/null && kill -9 "$pid" 2>/dev/null
    fi
    # Never leave a stale dead mount (a "Transport endpoint is not connected"
    # superblock would block the next cell's fuse_session_mount): force-remove.
    if mountpoint -q "$mp" 2>/dev/null; then
        umount -l "$mp" 2>/dev/null || true
        rmdir "$mp" 2>/dev/null || true
    fi
    LC_FUSEFULL_MOUNTED=""
    rm -f "$CELL_DIR/fusefull.mp" 2>/dev/null || true
    ok "fusefull leg: unmounted + committed the FUSE mount"
}

# lc_fusefull_commit — commit the live FUSE mount into the pool (clean
# unmount → oxidefsd adopts the dataset's superblock into the pool + syncs on
# a clean disconnect, making the FUSE data-plane writes C-visible). Idempotent:
# a no-op when the fusefull leg is not active or no live mount remains.
#
# WHY at the data-plane → control-plane boundary: the FUSE data plane
# (mkdir / write / rename / remove / chmod / utime) runs through the LIVE
# mount, whose writes live in the oxidefsd daemon's in-memory engine. The
# control plane (snapshot / clone / destroy / send-receive) runs through the
# oxide CLI, which opens its OWN pool instance — it cannot see the daemon's
# in-memory writes until they are COMMITTED into the pool. A clean unmount is
# exactly that commit (oxidefsd's clean-disconnect path: adopt the superblock
# + pool.sync). So the harness commits here, before the first control-plane
# op (snapshot_s1), so those ops + the ox2z interop (C imports the pool) see
# the FUSE-written data.
lc_fusefull_commit() {
    lc_fusefull_active || return 0
    local mp
    mp="$(cat "$CELL_DIR/fusefull.mp" 2>/dev/null || true)"
    [ -n "$mp" ] || return 0
    lc_fusefull_umount
}

# rc 99 = the CLI's "not yet implemented on the kernel driver" contract
# (ENOTSUP/ENOSYS/ENOTTY — the 25-vs-58 scope gap). On the kernel leg an op
# is a UNIT: the first 99 ends it as SKIP (the driver loop records it), not
# FAIL. The op runs in its own subshell, so `exit 99` is the clean "op done,
# classify SKIP" signal — a later assert in the same op would run against an
# unmet precondition (a read-back of data the data plane never wrote) and
# FAIL falsely.
lc_kernel_rc99() { # <desc> — consults the global RC
    [ "$LC_RESOLVED_DRIVER" = kernel ] && [ "$RC" -eq 99 ] || return 0
    printf '  SKIP  %s (kernel driver: not implemented)\n' "$1"
    exit 99
}

# ── basic vocabulary ────────────────────────────────────────────────────
ok() { printf '  ok    %s\n' "$*"; }

# A documented same-backend gap: the op is inapplicable on this backend
# (no verb, engine gap). Printed + counted; NOT a failure, the cell
# continues (the op is exercised on the other backend, where it is green).
gap() { printf '  GAP   %s\n' "$*"; }

# lc_gap_set <reason> — a documented same-backend gap (known engine
# defect) was hit mid-pass: record it (summary.tsv + results/gaps_<cell>)
# and mark the cell COMPROMISED, so the driver loop skips the remaining
# ops (the pool state is unreliable — running more ops is not evidence).
# Distinct from fail(): the cell still completes, and the row records the
# gap instead of a hard FAIL (flips to green when the defect is fixed).
LC_CELL_GAP=""
lc_gap_set() {
    LC_CELL_GAP="$1"
    printf '  GAP   %s — cell compromised, remaining ops skipped\n' "$1"
    printf '%s\n' "$1" >> "$RESULTS_DIR/gaps_${CELL:-unknown}.txt"
    # Durable across the per-op subshells (the LC_CELL_GAP env var alone
    # dies with the op's subshell): the driver loop reads this to SKIP the
    # remaining ops.
    printf '%s\n' "$1" > "${CELL_DIR:-$RESULTS_DIR}/gap-mark"
    return 0
}

fail() {
    printf '  FAIL  %s\n' "$*"
    printf '%s\n' "$*" >> "$RESULTS_DIR/FAILURES"
    exit 1
}

# ── command runners ─────────────────────────────────────────────────────
# lc_run <cmd...> → sets RC, OUT (stdout), ERR (stderr). No C kernel
# involvement (oxide CLI, plain shell ops).
lc_run() {
    OUT="$("$@" 2>"$WORK/err.txt")"
    RC=$?
    ERR="$(cat "$WORK/err.txt")"
}

# lc_run_c <timeout_s> <desc> <cmd...> — a C-kernel call, matrix.sh
# protocol: bounded (a hang must not wedge the harness) + dmesg-guarded
# (a kernel incident in the window fails the cell).
#   rc 0: command rc 0; rc 1: command failed (RC/OUT/ERR hold its state);
#   rc 2: TIMEOUT — kernel-wedge candidate; rc 3: dmesg guard hit.
lc_run_c() {
    local t="$1" desc="$2"; shift 2
    lc_dmesg_snapshot
    ( cd "$ROOT" && "${SUDO[@]}" timeout "$t" "$@" ) > "$WORK/c_out.txt" 2> "$WORK/c_err.txt"
    RC=$?
    OUT="$(cat "$WORK/c_out.txt")"
    ERR="$(cat "$WORK/c_err.txt")"
    if [ "$RC" -eq 124 ]; then
        printf '  FAIL  C-side timeout (%ss): %s — kernel-wedge candidate (poisoning the cell image set)\n' "$t" "$desc"
        return 2
    fi
    lc_dmesg_guard "$desc" || { printf '  FAIL  dmesg guard hit after: %s\n' "$desc"; return 3; }
    return 0
}

DM_BASE="$WORK/.dmesg_base"
lc_dmesg_snapshot() {
    "${SUDO[@]}" dmesg 2>/dev/null | wc -l | tr -d ' ' > "$DM_BASE" 2>/dev/null || echo 0 > "$DM_BASE"
}

# lc_dmesg_guard <desc> → 0 clean, 1 hits (matrix.sh protocol patterns).
lc_dmesg_guard() {
    local desc="$1" base n new hits
    base="$(cat "$DM_BASE" 2>/dev/null || echo 0)"
    n="$("${SUDO[@]}" dmesg 2>/dev/null | wc -l | tr -d ' ')"
    if [ "$n" -gt "$base" ]; then
        new="$("${SUDO[@]}" dmesg 2>/dev/null | tail -n $((n - base)))"
    else
        new=""
    fi
    hits="$(printf '%s\n' "$new" | grep -Ei 'kernel panic|PANIC at|Oops:|BUG: |NULL pointer|general protection|dbuf_write|dnode_sync' || true)"
    if [ -n "$hits" ]; then
        printf '%s\n' "$hits"
        return 1
    fi
    return 0
}

# oxide runners: OFS_ROOT env + CWD forced to the workspace root (l3x
# protocol: vdev paths resolve against CWD — we pass absolute paths too).
# Kernel leg: NO OFS_ROOT (it would force the in-process control-plane path)
# — the CLI is told `--driver=kernel --dev /dev/oxidefs` explicitly, and a
# rc 99 ends the op as SKIP (lc_kernel_rc99). The device node is
# root:root 0600, so the CLI runs under ${SUDO[@]} (empty when already
# root; lifecycle_run.sh re-derives SUDO after resolving SUDO_CMD).
lc_opool() {
    if [ "$LC_RESOLVED_DRIVER" = kernel ]; then
        OUT="$(cd "$ROOT" && "${SUDO[@]}" env -u OFS_ROOT "$BIN/opool" --driver=kernel --dev "$LC_KERNEL_DEV" "$@" 2>"$WORK/err.txt")"
    else
        OUT="$(cd "$ROOT" && env OFS_ROOT="${OFS_ROOT_DIR:?}" "$BIN/opool" "$@" 2>"$WORK/err.txt")"
    fi
    RC=$?
    ERR="$(cat "$WORK/err.txt")"
    lc_kernel_rc99 "opool $*"
}

lc_ofs() {
    if [ "$LC_RESOLVED_DRIVER" = kernel ]; then
        OUT="$(cd "$ROOT" && "${SUDO[@]}" env -u OFS_ROOT "$BIN/ofs" --driver=kernel --dev "$LC_KERNEL_DEV" "$@" 2>"$WORK/err.txt")"
    else
        OUT="$(cd "$ROOT" && env OFS_ROOT="${OFS_ROOT_DIR:?}" "$BIN/ofs" "$@" 2>"$WORK/err.txt")"
    fi
    RC=$?
    ERR="$(cat "$WORK/err.txt")"
    lc_kernel_rc99 "ofs $*"
}

# lc_ofs_read_md5 <dataset> <path> → MD5=<hash> RC=<ofs rc>.
# Streams `ofs fs read` to a temp file and hashes THAT: the OUT="$(...)"
# capture in lc_ofs strips trailing newlines ($(…) semantics), which would
# corrupt the hash of any file ending in \n (every lc_pattern payload).
# Byte-exactness verified: direct-pipe md5 == C-side md5 (l3x probe 2026-10-30).
lc_ofs_read_md5() {
    local ds="$1" p="$2" tf
    tf="$(mktemp "$WORK/.readtmp.XXXXXX")"
    if [ "$LC_RESOLVED_DRIVER" = kernel ]; then
        ( cd "$ROOT" && "${SUDO[@]}" env -u OFS_ROOT "$BIN/ofs" --driver=kernel --dev "$LC_KERNEL_DEV" fs read "$ds" "$p" ) > "$tf" 2> "$WORK/err.txt"
    else
        ( cd "$ROOT" && env OFS_ROOT="${OFS_ROOT_DIR:?}" "$BIN/ofs" fs read "$ds" "$p" ) > "$tf" 2> "$WORK/err.txt"
    fi
    RC=$?
    lc_kernel_rc99 "ofs fs read $ds/$p"
    if [ "$RC" -ne 0 ]; then
        MD5=""
        ERR="$(cat "$WORK/err.txt")"
        rm -f "$tf"
        return 1
    fi
    MD5="$(md5sum "$tf" | cut -d' ' -f1)"
    rm -f "$tf"
}

# zfs mountpoint of the cell's data dataset (fresh per call — altroot is
# NON-persistent across an export/import, l3x note).
lc_zfs_mp() {
    local out rc
    out="$("${SUDO[@]}" timeout "$CZ_TIMEOUT" zfs list -H -o mountpoint "$POOL/data" 2>"$WORK/err.txt")"
    rc=$?
    if [ "$rc" -ne 0 ] || [ -z "$out" ]; then
        fail "zfs mountpoint of $POOL/data (rc=$rc err=$(cat "$WORK/err.txt"))"
    fi
    printf '%s' "$out" | tr -d '[:space:]'
}

# ── assertions (tests/parity/lib.sh conventions) ─────────────────────────
assert_rc() { # expected actual desc
    if [ "$2" -eq "$1" ]; then ok "$3 (rc=$1)"; else fail "$3: expected rc=$1, got rc=$2 (stderr: ${ERR:-})"; fi
}

assert_eq() { # desc expected actual
    if [ "$2" = "$3" ]; then ok "$1"; else fail "$1: expected [$2], got [$3]"; fi
}

assert_contains() { # desc needle haystack
    case "$3" in
        *"$2"*) ok "$1" ;;
        *) fail "$1: [$3] does not contain [$2]" ;;
    esac
}

# ── deterministic reproducible content (the parity payloads) ────────────
# lc_pattern <seed> <n_bytes> → stdout. Byte-identical for the same
# (seed, n) on any backend / language (the Rust mirror uses the same
# format string in commands/ofs/tests/lifecycle_parity.rs).
lc_pattern() {
    local seed="$1" n="$2" i=0
    while [ "$i" -lt "$n" ]; do
        printf 'lc %s %08d\n' "$seed" "$i"
        i=$((i + 1))
    done
}

# lc_scrub_md5 — the cell's zz_scrub.bin reference md5 (persisted by
# create_files to $CELL_DIR/scrub-md5.txt; ops run in their own subshells,
# so the LC_SCRUB_MD5 env var alone would not survive across ops — the file
# is the durable carrier).
lc_scrub_md5() {
    printf '%s' "$(cat "$CELL_DIR/scrub-md5.txt" 2>/dev/null)"
}

# ── the fingerprint (the normalized cross-backend state snapshot) ───────
# Layout (lc-fingerprint v1):
#   CELL  cell=<id> vdev=<type> builder=<backend> pool=<name>
#   TREE  <name>|<type>|<origin>            (sorted; datasets + snapshots)
#   FILES <relpath>|<size>|<mode>|<md5>     (sorted, under pool/data)
#   TOPOLOGY tops=<n> types=<csv> legs=<n>
#   SCRUB <event lines>                      (scrub_rebuild appends)
#
# The interop read-back (foreign backend) and the cross-cell comparison
# are all plain text compares of these sections.

# lc_fp_tree <backend> → the TREE section body.
lc_fp_tree() {
    local backend="$1"
    if [ "$backend" = zfs ]; then
        lc_run_c 20 "zfs list -r -t all" zfs list -H -r -t all -o name,type,origin "$POOL"
        [ "$RC" -eq 0 ] || fail "fingerprint tree (zfs): rc=$RC err=${ERR:-}"
        printf '%s\n' "$OUT" | tr '\t' '|' | LC_ALL=C sort
    else
        if [ "$LC_RESOLVED_DRIVER" = kernel ]; then
            # The kernel driver has no dataset-listing command (`ofs list` is
            # FUSE-only) — the TREE section is SKIP (one-sided; the
            # state-parity row records it, not FAIL).
            printf '  SKIP  fingerprint TREE (kernel leg: no dataset listing command)\n'
            return 0
        fi
        lc_ofs list --pool "$POOL" --snaps -o name,type,origin
        [ "$RC" -eq 0 ] || fail "fingerprint tree (oxide): rc=$RC err=${ERR:-}"
        printf '%s\n' "$OUT" | awk 'NF >= 3 && $1 != "NAME" {print $1 "|" $2 "|" $3}' | LC_ALL=C sort
    fi
}

# lc_fp_files <backend> → the FILES section body (sorted, all files under
# pool/data including zz_scrub.bin — the comparison decides what to filter).
lc_fp_files() {
    local backend="$1"
    if [ "$backend" = zfs ]; then
        local mp f rel
        mp="$(lc_zfs_mp)"
        [ -d "$mp" ] || fail "fingerprint files (zfs): mountpoint $mp missing"
        # (exclude .zfs — the snapshot pseudo-tree is not part of the live inventory)
        # `stat -c` is GNU-only; FreeBSD's `stat` uses `-f` with BSD format
        # words (%z = size, %Lp = octal mode — GNU's %s / %a).
        local st_flag st_size st_mode
        if [ "$(lc_os)" = FreeBSD ]; then st_flag=-f; st_size=%z; st_mode=%Lp; else st_flag=-c; st_size=%s; st_mode=%a; fi
        "${SUDO[@]}" find "$mp" -type f -not -path "$mp/.zfs/*" | LC_ALL=C sort | while IFS= read -r f; do
            rel="${f#"$mp"/}"
            printf '%s|%s|%s|%s\n' \
                "$rel" \
                "$("${SUDO[@]}" stat $st_flag "$st_size" "$f")" \
                "$("${SUDO[@]}" stat $st_flag "$st_mode" "$f")" \
                "$("${SUDO[@]}" md5sum "$f" | cut -d' ' -f1)"
        done
    else
        if [ "$LC_RESOLVED_DRIVER" = kernel ]; then
            # The fs data plane (ls/stat/read) is FUSE-only — the FILES
            # section is SKIP (one-sided; the state-parity row records it).
            printf '  SKIP  fingerprint FILES (kernel leg: the fs data plane is FUSE-only)\n'
            return 0
        fi
        lc_fp_walk_files_oxide ""
    fi
}

# lc_fp_walk_files_oxide <relprefix> — recursive `ofs fs ls` + `stat`
# (directory/regular-file from the mode line) + `fs read | md5sum`.
lc_fp_walk_files_oxide() {
    local prefix="$1" entries e p size mode md5
    if [ -n "$prefix" ]; then
        lc_ofs fs ls "$POOL/data" "$prefix"
    else
        lc_ofs fs ls "$POOL/data"
    fi
    [ "$RC" -eq 0 ] || fail "fs ls ${prefix:-<root>}: rc=$RC err=${ERR:-}"
    for e in $OUT; do
        p="${prefix:+$prefix/}$e"
        lc_ofs fs stat "$POOL/data" "$p"
        [ "$RC" -eq 0 ] || fail "fs stat $p: rc=$RC err=${ERR:-}"
        # `ofs fs stat` renders `mode: NNNN (kind)` followed by uid/gid
        # lines, so the kind must be matched ANYWHERE (a trailing-anchored
        # `*"(directory)"` would never match once uid/gid follow).
        case "$OUT" in
            *"(directory)"*)
                lc_fp_walk_files_oxide "$p"
                ;;
            *"(regular file)"*)
                size="$(printf '%s\n' "$OUT" | sed -nE 's/^size: ([0-9]+).*/\1/p')"
                mode="$(printf '%s\n' "$OUT" | sed -nE 's/^mode: ([0-9]+).*/\1/p')"
                lc_ofs_read_md5 "$POOL/data" "$p"
                [ "$RC" -eq 0 ] || fail "fs read $p: rc=$RC err=${ERR:-}"
                md5="$MD5"
                printf '%s|%s|%s|%s\n' "$p" "$size" "$mode" "$md5"
                ;;
            *)
                fail "fs stat $p: unrecognized entry type: $(printf '%s' "$OUT" | head -2 | tr '\n' ' ')"
                ;;
        esac
    done
}

# lc_fp_topology — the TOPOLOGY section body. Derived from the cell's
# vdev type + the ops it ran (attach/add are live-asserted in their own
# ops against each backend's status output); both backends therefore
# emit the identical line for the same vdev type.
lc_fp_topology() {
    local base total tops
    case "$LC_VDEV" in
        single) base=1;  total=4;  tops=3 ;;   # attach: 1→mirror; add_mixed_size_vdevs: +2 singles
        mirror) base=2;  total=4; tops=2 ;;   # add_same_layout: +mirror
        raidz1) base=3;  total=6; tops=2 ;;   # add_same_layout: +raidz1
        raidz2) base=4;  total=8; tops=2 ;;
        raidz3) base=5;  total=10; tops=2 ;;
        # draid1 (3-data + 1-parity over 4 legs) + spare (a mirror, 2 data
        # legs + a spare device — the spare is not a data leg, so the
        # topology is a 2-leg mirror): the redundant flow WITHOUT
        # add_same_layout_vdev (the oxide `opool add` has no draid / spare
        # verb — a documented VDEV-3/5 gap), so the base legs are the whole
        # pool (tops=1) and total = base.
        draid1) base=4;  total=4; tops=1 ;;
        # draid2/draid3: parity-2/3 over 6 legs (4-data/2-parity,
        # 3-data/3-parity), no add_same_layout_vdev (the oxide `opool add`
        # has no draid verb — a documented VDEV-3 gap), so the base legs are
        # the whole pool (tops=1) and total = base.
        draid2) base=6;  total=6; tops=1 ;;
        draid3) base=6;  total=6; tops=1 ;;
        spare)  base=2;  total=2; tops=1 ;;
        # special / log / cache: a mirror of the first two legs (tops=2)
        # plus one add-on allocation-class device (special top / log top /
        # cache L2ARC) — the add-on is a third top in the config, so
        # tops=3. The device count (total) is the mirror's 2 data legs +
        # the add-on = 3.
        special) base=2; total=3; tops=3 ;;
        log)     base=2; total=3; tops=3 ;;
        cache)   base=2; total=3; tops=3 ;;
        # Default: any vdev not explicitly listed (a new type) is a single
        # top of its base legs — tops=1, total=base. This is the safe
        # fallback (the old `*` case that left `tops` unbound was a bug —
        # under `set -u` it crashed the fingerprint write, which masked the
        # real cell result; now every vdev type gets a defined topology).
        *)      base=1;  total=1; tops=1 ;;
    esac
    # The spare cell's spare device is in the `spares:` section, not the
    # mirror — the topology carries the spare count so the fingerprint
    # reflects the optional addition (C `zpool status`'s `spares` block).
    local spares=0
    [ "$LC_VDEV" = spare ] && spares=1
    printf 'tops=%s types=%s legs=%s (base=%s, spares=%s)\n' "$tops" "$LC_VDEV" "$total" "$base" "$spares"
}

# lc_write_fingerprint — capture the cell's final live state.
lc_write_fingerprint() {
    {
        printf '# lc-fingerprint v1\n'
        printf 'CELL cell=%s vdev=%s builder=%s pool=%s\n' "$CELL" "$LC_VDEV" "$BACKEND" "$POOL"
        printf 'TREE\n'
        lc_fp_tree "$BACKEND"
        printf 'FILES\n'
        lc_fp_files "$BACKEND"
        printf 'TOPOLOGY\n'
        printf '%s\n' "$(lc_fp_topology)"
        printf 'SCRUB\n'
        [ -f "$FP_SCRUB" ] && cat "$FP_SCRUB"
    } > "$FP_FILE"
    ok "fingerprint captured → $FP_FILE"
}

# lc_fp_section <fpfile> <SECTION> → the section body (up to the next
# header or EOF).
lc_fp_section() {
    awk -v sec="$2" '
        $0 == sec {f=1; next}
        f && /^[A-Z]+$/ {exit}
        f {print}
    ' "$1"
}

# lc_compare_fp <fpA> <fpB> <exclude_rel|-> [sections...] — compare the
# named sections (default TREE FILES TOPOLOGY SCRUB) after filtering the
# excluded file (default: none).
#
# Cross-backend normalizations (both backends render "-" for an empty
# origin, so no origin mapping is needed):
#   TREE    the two cells' pools have DIFFERENT names (lc_<vdev>_ox vs
#           lc_<vdev>_zfs) — each fp's own CELL-line pool name is mapped
#           to __POOL__ before the compare (the interop read-back uses
#           the same pool name on both sides, so the mapping is a no-op
#           there).
#   FILES   the MODE column is projected out (rel|size|md5) when
#           LC_FILES_NOV=1 — the oxide setattr gap (no chmod/utime verb)
#           makes one file's mode legitimately diverge across cells, and
#           oxide renders modes as 4-digit octal (0644) vs zfs stat %a
#           (644). The mode column stays IN the fingerprint itself for
#           per-backend evidence; content (size + md5) is the bar.
lc_compare_fp() {
    local a="$1" b="$2" excl="${3:--}" secs="${4:-TREE FILES TOPOLOGY SCRUB}" sa sb
    local s pool_a pool_b
    pool_a="$(sed -n 's/^CELL .*pool=//p' "$a" | awk '{print $1}')"
    pool_b="$(sed -n 's/^CELL .*pool=//p' "$b" | awk '{print $1}')"
    for s in $secs; do
        sa="$(lc_fp_section "$a" "$s" | LC_ALL=C sort)"
        sb="$(lc_fp_section "$b" "$s" | LC_ALL=C sort)"
        if [ "$excl" != "-" ]; then
            sa="$(printf '%s\n' "$sa" | grep -v "^${excl}|" | LC_ALL=C sort)"
            sb="$(printf '%s\n' "$sb" | grep -v "^${excl}|" | LC_ALL=C sort)"
        fi
        if [ "$s" = "TREE" ] && [ -n "$pool_a" ] && [ -n "$pool_b" ]; then
            sa="$(printf '%s\n' "$sa" | sed -E "s/^${pool_a}([/|])/__POOL__\1/; s/^${pool_a}$/__POOL__/")"
            sb="$(printf '%s\n' "$sb" | sed -E "s/^${pool_b}([/|])/__POOL__\1/; s/^${pool_b}$/__POOL__/")"
        fi
        if [ "$s" = "FILES" ] && [ "${LC_FILES_NOV:-0}" = 1 ]; then
            sa="$(printf '%s\n' "$sa" | awk -F'|' 'NF >= 4 {print $1 "|" $2 "|" $4}')"
            sb="$(printf '%s\n' "$sb" | awk -F'|' 'NF >= 4 {print $1 "|" $2 "|" $4}')"
        fi
        if [ "$sa" = "$sb" ]; then
            ok "fingerprint section $s: identical across backends"
        else
            fail "fingerprint section $s MISMATCH:
--- $s in $a ---
$sa
--- $s in $b ---
$sb"
        fi
    done
}

# ── the scrub-corruption pattern (p07_scrub.sh, generalized) ────────────
# The scrub-target payload (zz_scrub.bin) is incompressible (urandom), so
# its first bytes are stored verbatim on the legs and can be located by
# hex search (a metadata block can never match random bytes). The 512 B
# ladder + all-legs scan covers the raidz stripe layout (a raidz block is
# distributed across its legs, so the 4 KiB run may not appear contiguously
# on any single leg).
LC_LOCATED_LEG=""
LC_LOCATED_OFF=""
LC_CORRUPT_LEN=512

lc_locate_scrub_block() { # <ref_file> <leg1> [leg2...]
    local ref="$1"; shift
    # 2048 in the ladder: the raidz live probe located a 2048 B run (not
    # 4096) on a leg — the stripe layout splits longer runs.
    local lens=(4096 2048 1024 512) len leg hex off
    # TB-scale legs: the data region sits past the 16 GiB metaslab boundary
    # (bottom-up allocation — the first data block lands at ~16.004 GiB on
    # an 8T leg, C and oxide alike), so the old 4–128 MiB windowed scan
    # misses it. The legs are SPARSE (truncate) — iterate DATA extents only
    # (SEEK_DATA/SEEK_HOLE; the SPA label + a few MiB of data are the only
    # allocated regions, so the walk is O(data), not O(leg size)) and
    # needle-search each extent. Caps: 32 MiB per extent, 2 GiB scanned per
    # leg (the data payload is at most 4 MiB). A false hit is impossible
    # (a metadata block can never match the random ref); the needle (≤ 4096
    # B) cannot straddle an extent boundary (extents are contiguous data).
    command -v python3 >/dev/null 2>&1 \
        || fail "lc_locate_scrub_block needs python3 (the SEEK_DATA extent walk)"
    for len in "${lens[@]}"; do
        hex="$(od -An -tx1 -v -N "$len" "$ref" | tr -d ' \t\n')"
        [ -n "$hex" ] || fail "could not hex-encode the ref start"
        for leg in "$@"; do
            off="$(python3 - "$leg" "$hex" <<'PY'
import os, sys
leg, needle = sys.argv[1], bytes.fromhex(sys.argv[2])
fd = os.open(leg, os.O_RDONLY)
size = os.fstat(fd).st_size
CAP_EXTENT, CAP_TOTAL = 32 * 2**20, 2 * 2**30
pos, scanned, found = 0, 0, -1
while pos < size and scanned < CAP_TOTAL and found < 0:
    try:
        start = os.lseek(fd, pos, os.SEEK_DATA)
    except OSError:
        break                                  # no more data extents
    try:
        end = os.lseek(fd, start, os.SEEK_HOLE)
    except OSError:
        end = size                             # data runs to EOF
    end = min(end, start + CAP_EXTENT)
    p, tail = start, b""
    while p < end and found < 0 and scanned < CAP_TOTAL:
        chunk = os.pread(fd, min(4 * 2**20, end - p), p)
        if not chunk:
            break
        buf = tail + chunk
        idx = buf.find(needle)
        if idx >= 0:                           # needle crossing a chunk seam
            found = p - len(tail) + idx
        else:
            tail = buf[-(len(needle) - 1):] if len(buf) > len(needle) else b""
            p += len(chunk)
            scanned += len(chunk)
    pos = end
os.close(fd)
print(found)
PY
)"
            if [ -n "$off" ] && [ "$off" -ge 0 ] 2>/dev/null; then
                LC_LOCATED_LEG="$leg"
                LC_LOCATED_OFF="$off"
                LC_CORRUPT_LEN="$len"
                return 0
            fi
        done
    done
    return 1
}
