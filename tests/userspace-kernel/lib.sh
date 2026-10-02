#!/usr/bin/env bash
# Shared helpers for the userspace-kernel harness (70_PLAN §4.3 / §7).
#
# Conventions carried over from tests/parity/lib.sh:
#   ok/note/fail/skip — status output (fail exits 1, skip exits 99)
#   run_cmd           — run a command, capture RC/OUT/ERR
#   SKIP (exit 99)    — a row is not applicable here (e.g. the K1 ENOSYS stub is
#                       not a real oracle); not a failure, so nothing is recorded
#                       in FAILURES.
#
# Paths are resolved from this file's location so the scripts work regardless of
# the process CWD (record.sh cds to the repo root to run cargo).
set -u

USK_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
USK_ROOT="$(cd "$USK_DIR/../.." && pwd)"
USK_FIX="$USK_DIR/fixtures"
USK_MANIFEST="$USK_FIX/manifest.tsv"
USK_SUMMARY="$USK_DIR/summary.tsv"

ok()   { printf '  ok    %s\n' "$*"; }
note() { printf '  note  %s\n' "$*"; }
fail() {
    printf '  FAIL  %s\n' "$*"
    printf '%s\n' "$*" >> "$USK_DIR/FAILURES"
    exit 1
}

# run_cmd cmd... → sets RC, OUT (stdout), ERR (stderr).
run_cmd() {
    local errf
    errf="$(mktemp)"
    OUT="$("$@" 2>"$errf")"
    RC=$?
    ERR="$(cat "$errf")"
    rm -f "$errf"
}

# skip() — a test/row inapplicable to this environment. Prints SKIP and exits 99
# (the exit-99 convention from tests/parity/lib.sh — not a failure).
skip() {
    printf '  SKIP  %s\n' "$*"
    exit 99
}

# ── L2 summary.tsv (70_PLAN §6.2) ────────────────────────────────────────────
# Columns: fixture  cmd  class  errno_golden  errno_live  note
summary_init() { printf 'fixture\tcmd\tclass\terrno_golden\terrno_live\tnote\n' > "$USK_SUMMARY"; }

# emit_manifest_rows <class> <errno_live> <note> — one summary row per manifest
# data row (the uniform PASS/DIFF/SKIP outcomes replay.sh reports).
emit_manifest_rows() {
    local class="$1" live="$2" note="$3"
    [ -f "$USK_MANIFEST" ] || return 0
    tail -n +2 "$USK_MANIFEST" | while IFS=$'\t' read -r fix cmd _fcase errno _cnum; do
        [ -n "$fix" ] || continue
        printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$fix" "$cmd" "$class" "$errno" "$live" "$note" >> "$USK_SUMMARY"
    done
}

# ── Module refcount guard (G4: refcount 0 at exit) ──────────────────────────
# refcount_zero <mod> — 0 when the module is absent or its refcount is 0; 1
# when it is loaded with a non-zero refcount (a leaked / wedged module).
refcount_zero() {
    local mod="$1" rc
    rc="$(lsmod 2>/dev/null | awk -v m="$mod" '$1==m {print $3; exit}')"
    [ -z "$rc" ] && return 0
    [ "$rc" = "0" ]
}
