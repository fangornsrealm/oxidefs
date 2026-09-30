#!/usr/bin/env bash
# Shared helpers for the D01–D04 parity harness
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

md5of() { md5sum "$1" | cut -d' ' -f1; }

# skip() — a test (or subpath) inapplicable to this backend: an engine gap
# (K6-13/K5) or a K8a gate. Prints SKIP and exits 99; run.sh's run_x records
# the row as SKIP and continues (the exit-99 convention — not a failure,
# so nothing is recorded in FAILURES).
skip() {
    printf '  SKIP  %s\n' "$*"
    exit 99
}
