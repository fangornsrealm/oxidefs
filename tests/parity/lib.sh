#!/usr/bin/env bash
# Shared helpers for the D01–D06 parity harness
# (PLAN_integration_test_harness.md §1: assert (a) exit codes, (b) normalized
# CLI output, (c) on-disk effects / md5).
#
# The D scripts run as subprocesses with the environment set by run.sh:
#   BACKEND   zfs | oxide
#   POOL      the harness pool name
#   BIN       the workspace target/debug directory
#   WORK      scratch dir (vdev image, reference payloads)
#   ALTROOT   (zfs) the zfs altroot; (oxide) empty
#   OFS_ROOT  (oxide) the engine root; (zfs) empty
#   SUDO_CMD  (zfs) the sudo command (empty when already root); (oxide) empty
#
# A failed assertion prints `FAIL`, records it in results/FAILURES, and
# exits 1 — run.sh stops on the first red (harness §3).
set -u

PARITY_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RESULTS_DIR="$PARITY_DIR/results"
WORK="${WORK:-$RESULTS_DIR/work}"
mkdir -p "$WORK"

ok() { printf '  ok    %s\n' "$*"; }

fail() {
    printf '  FAIL  %s\n' "$*"
    printf '%s\n' "$*" >> "$RESULTS_DIR/FAILURES"
    exit 1
}

# run_cmd cmd... → sets RC, OUT (stdout), ERR (stderr).
run_cmd() {
    OUT="$("$@" 2>"$WORK/err.txt")"
    RC=$?
    ERR="$(cat "$WORK/err.txt")"
}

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

assert_first_line() { # desc expected haystack
    local first
    first="$(printf '%s\n' "$3" | sed -n '1p')"
    if [ "$first" = "$2" ]; then ok "$1"; else fail "$1: first line expected [$2], got [$first]"; fi
}

md5of() { md5sum "$1" | cut -d' ' -f1; }

# skip() — a test (or subpath) inapplicable to this backend: an engine gap
# (K6-13/K5) or a K8a gate. Prints SKIP and exits 99; run.sh's run_x records
# the row as SKIP and continues (the exit-99 convention — not a failure,
# so nothing is recorded in FAILURES).
skip() {
    printf '  SKIP  %s\n' "$*"
    exit 99
}

# ── K7-10 (P07–P09) helpers ─────────────────────────────────────────────
# P07–P09 build their OWN scratch pools (distinct from the harness $POOL, which
# is a single vdev / a Phase-2 `--size` pool — neither fits the mirror or
# single-attach shapes, and the oxide scrub/add/attach verbs run only on an
# SPA-engine pool, not the Phase-2 pool). These helpers are backend-agnostic
# where possible — each branches on $BACKEND (zfs → $SUDO_CMD over $ALTROOT;
# oxide → the $BIN/ofs data-plane). The harness $POOL is left untouched.

# wait_scan_zfs <pool> — poll `zpool status -v` until the active scan
# (resilver / scrub) has quiesced: no `in progress` scan line and no
# `(resilvering)` leg. zfs-only (uses $SUDO_CMD); the oxide P drivers wait
# synchronously via `opool … -w`. Times out at 120s; returns 0 when quiesced,
# 1 on timeout. (K7-10 P09: the attach resilver runs in the background.)
wait_scan_zfs() {
    local pool="$1" deadline=$(( $(date +%s) + 120 ))
    local S=( $SUDO_CMD )
    while [ "$(date +%s)" -lt "$deadline" ]; do
        if ! "${S[@]}" zpool status -v "$pool" 2>/dev/null | grep -qE 'in progress|resilvering'; then
            return 0
        fi
        sleep 1
    done
    return 1
}

# corrupt_leg <device> <seek_mb> <count_mb> — overwrite a data region (past the
# labels) of a backing device with random bytes (K7-10 P07 corruption). The
# write is buffered; a subsequent `sync` (by the caller) flushes it to disk.
# zfs devices are /dev/loopN (via $SUDO_CMD); oxide devices are the backing
# file (no sudo).
corrupt_leg() {
    local dev="$1" seek="$2" count="$3"
    if [ "$BACKEND" = zfs ]; then
        local S=( $SUDO_CMD )
        "${S[@]}" dd if=/dev/urandom of="$dev" bs=1M seek="$seek" count="$count" conv=notrunc status=none
    else
        dd if=/dev/urandom of="$dev" bs=1M seek="$seek" count="$count" conv=notrunc status=none
    fi
}

# pool_file_md5 <pool> <ds> <file> → md5 of <pool>/<ds>/<file>
pool_file_md5() {
    local pool="$1" ds="$2" file="$3"
    if [ "$BACKEND" = zfs ]; then
        local S=( $SUDO_CMD )
        "${S[@]}" md5sum "$ALTROOT/$pool/$ds/$file" 2>/dev/null | cut -d' ' -f1
    else
        "$BIN/ofs" fs read "$pool/$ds" "$file" 2>/dev/null | md5sum | cut -d' ' -f1
    fi
}

# scan_line <status_text> → the first "scan:" line (empty when none)
scan_line() { printf '%s\n' "$1" | grep -m1 'scan:' || true; }

# repaired_size <status_text> → the size token after "repaired" (e.g. 0B / 4.0M)
repaired_size() { printf '%s\n' "$1" | sed -nE 's/.*repaired ([^ ]+) .*/\1/p' | head -1; }

# leg_cksum <status_text> <leg_name> → the CKSUM column (field 5) of the named
# leg in `zpool status -v` (empty when the leg isn't found).
leg_cksum() {
    printf '%s\n' "$1" | awk -v leg="$2" '$1==leg {print $5; exit}'
}
