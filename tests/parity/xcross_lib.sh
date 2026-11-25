#!/usr/bin/env bash
# xcross_lib.sh — shared scaffolding for the cross-backend X legs (W5.4,
# 16.01 §2.4). Each leg drives BOTH backends at once: C (live OpenZFS, via
# $SUDO_CMD) and oxide (the $BIN CLIs on a DEDICATED OFS_ROOT, so the
# cross pools never share a registry with the harness $POOL).
#
# HAZARD discipline (16.01 §2.4 — never relax):
#   - single-top throwaway pools only (C-import wedge class; the P08
#     multi-top defect is fixed, but the cross legs stay single-top per spec);
#   - every C-side op under `timeout 30`;
#   - dmesg-guarded (diff vs the baseline line count — abort on
#     panic/oops/VERIFY/BUG/Call Trace);
#   - ONE pass per direction, no retry loops;
#   - teardown ONLY on the success path — a failure leaves the stream
#     files + the workdir cells for forensics.
#
# The scripts source this and then lib.sh's asserts. `ok`/`fail`/
# `assert_*` come from lib.sh (fail appends to results/FAILURES).

set -u

PARITY_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib.sh
. "$PARITY_DIR/lib.sh"

S=( $SUDO_CMD )

# xc_c <cmd...> — a C-side op under `timeout 30` (sets RC/OUT/ERR).
xc_c() {
    OUT="$(timeout 30 ${S[@]} "$@" 2>"$WORK/xc-err.txt")"
    RC=$?
    ERR="$(cat "$WORK/xc-err.txt" 2>/dev/null)"
}

# xc_cok <desc> — assert the last xc_c returned 0.
xc_cok() {
    if [ "$RC" -eq 0 ]; then ok "$1 (rc=0)"; else fail "$1: expected rc=0, got rc=$RC (stderr: ${ERR:-})"; fi
}

# xc_csend <outfile> <zfs send args...> — a C-side `zfs send` with stdout
# streaming STRAIGHT to <outfile>. Must not go through xc_c: its command
# substitution would capture the stream into a variable (dropping NUL
# bytes) and leave the file empty. Sets RC/ERR like xc_c, and RETURNS
# RC (callers do `RC=$?` after the call — the trailing ERR read would
# otherwise mask a real rc≠0 as 0).
xc_csend() {
    local out="$1"; shift
    timeout 30 ${S[@]} "$@" > "$out" 2>"$WORK/xc-err.txt"
    RC=$?
    ERR="$(cat "$WORK/xc-err.txt" 2>/dev/null)"
    return "$RC"
}

# xc_ox <OFS_ROOT> <ofs|opool> <args...> — an oxide CLI op (sets RC/OUT/ERR).
xc_ox() {
    local root="$1" bin="$2"; shift 2
    OUT="$(env OFS_ROOT="$root" "$BIN/$bin" "$@" 2>"$WORK/xc-err.txt")"
    RC=$?
    ERR="$(cat "$WORK/xc-err.txt" 2>/dev/null)"
}

# xc_oxok <desc> — assert the last xc_ox returned 0.
xc_oxok() {
    if [ "$RC" -eq 0 ]; then ok "$1 (rc=0)"; else fail "$1: expected rc=0, got rc=$RC (stderr: ${ERR:-})"; fi
}

# ── dmesg guard (the HAZARD abort) ───────────────────────────────────────
XC_DMESG_BASE="$("${S[@]}" dmesg 2>/dev/null | wc -l)"

xc_dmesg_guard() { # <stage label>
    local now n
    now="$("${S[@]}" dmesg 2>/dev/null | wc -l)"
    if [ "$now" -gt "$XC_DMESG_BASE" ]; then
        n="$("${S[@]}" dmesg 2>/dev/null | tail -n +$((XC_DMESG_BASE + 1)))"
        if printf '%s\n' "$n" | grep -qEi 'panic|oops|VERIFY|BUG:|Call Trace'; then
            printf '  HAZARD  dmesg after [%s]:\n%s\n' "$1" "$n"
            printf '%s\n' "xcross dmesg hazard after [$1]" >> "$RESULTS_DIR/FAILURES"
            exit 2 # first red (harness §3); the machine likely needs a reboot
        fi
    fi
    ok "dmesg clean after [${1}]"
}

# xc_pre_clean <pool>... — idempotent pre-pass: remove same-named stale pools
# (imported or exported) + the datasets on them, so a previously failed run
# cannot trip C's "part of potentially active pool" label check on the
# freshly truncated images (the W5.2b-era harness artifact).
xc_pre_clean() {
    local p
    for p in "$@"; do
        timeout 30 ${S[@]} zfs destroy -r "$p" 2>/dev/null || true
        timeout 30 ${S[@]} zpool destroy -f "$p" 2>/dev/null || true
    done
}

# xc_cmount <ds> — `zfs mount` tolerating an already-mounted dataset (a plain
# `zfs receive` auto-mounts when a mountpoint is free; only the `-F` path
# leaves the target unmounted).
xc_cmount() {
    xc_c zfs mount "$1"
    if [ "$RC" -eq 0 ]; then
        ok "C: mount $1 (rc=0)"
        return 0
    fi
    case "$ERR" in
        *"already mounted"*) ok "C: $1 already mounted (auto-mounted by receive)"; return 0 ;;
    esac
    fail "C: mount $1: expected rc=0, got rc=$RC (stderr: ${ERR:-})"
}

# xc_md5 <file> → md5 (C-side read-backs; oxide read-backs pipe `ofs fs read`).
xc_md5() { md5sum "$1" 2>/dev/null | cut -d' ' -f1; }
