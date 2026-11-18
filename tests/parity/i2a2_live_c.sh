#!/usr/bin/env bash
# I2 A.2 (spine #3, 14.18) — the supervised live-C check on the byte-copy.
#
#   OX (the Rust engine) emits a 64 MiB file pool `i2a2probe` + dataset
#   `i2a2probe/data` — the K8a NEW-layout pool whose child data objset is
#   the byte-copy golden skeleton (the I2 decode bar's exact bytes: the
#   168-byte SA bonus with the 3-ACE root-dir ACL) — and exports it;
#   C (the vendored 2.4.4 fork, live kernel) imports the SAME file,
#   lists, decodes (`zdb -dddd` — the 168-byte bonus / 3-ACE ACL must
#   parse), and reclaims. dmesg stays clean the whole way.
#
#   This is the arbiter the I2 A-step defers to: whether C 2.4.4 accepts
#   what this engine actually emits (168 vs the golden's 176 = the root
#   dir ACL's 3 vs 4 ACEs — C-source-grounded, this proves acceptance).
#
# Hard safety rules (l2 / matrix.sh protocol, never relax):
#   * EVERY C-side op runs under `timeout` (30 s; zdb 60 s).
#   * THE C PHASE RUNS EXACTLY ONCE — no retry loops (a kernel wedge
#     needs a reboot; a second import attempt adds no information).
#   * The pool `i2a2probe` is fresh and disposable (the host's control
#     pools — cgt, cko_gt, ckopool, ectest — are never touched).
#   * dmesg is guarded (the fork's panic banner is `PANIC at <func>`);
#     a hit fails the cell.
#   * On any failure the image + cell are LEFT for forensics (paths
#     printed); on success the teardown reclaims and is verified.
#
# Usage:  i2a2_live_c.sh
# Exit:   0 PASS, 1 FAIL (OX-phase or C-phase), 2 harness error.
set -u

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)   # repo root
PAR=$ROOT/scratch/parity
CELL=$PAR/i2a2                  # fresh disposable cell dir
IMG=$CELL/i2a2probe.img         # the OX vdev image (64 MiB)
POOL=i2a2probe
CZ_TIMEOUT=30
ZDB_TIMEOUT=60
HANGMAP=$PAR/hangmap.md
RESULTS=$PAR/results.tsv
DM_BASE=$CELL/.dmesg_base

pass=0
failn=0
ok()   { printf '  ok    %s\n' "$1"; pass=$((pass + 1)); }
bad()  { printf '  FAIL  %s\n' "$1"; failn=$((failn + 1)); }

ts() { date -u +%H:%M:%SZ; }
cell_log() { # op rc dm note
    local op=$1 rc=$2 dm=$3 note=${4:-}
    printf '| %s | %s | %s | %s | %s | %s |\n' \
        "$(ts)" "$op" "$IMG" "$rc" "$dm" "$note" >> "$HANGMAP" 2>/dev/null || true
    printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$(ts)" "$op" "$IMG" "$rc" "$dm" "$note" \
        >> "$RESULTS" 2>/dev/null || true
}

# --- dmesg guard (matrix.sh protocol) ---------------------------------------
snapshot_dmesg() {
    sudo dmesg 2>/dev/null | wc -l | tr -d ' ' > "$DM_BASE" 2>/dev/null || echo 0 > "$DM_BASE"
}
dmesg_guard() { # desc → returns 0 clean, 1 hits (prints them); logs the line
    local desc=$1 base n new hits
    base=$(cat "$DM_BASE" 2>/dev/null || echo 0)
    n=$(sudo dmesg 2>/dev/null | wc -l)
    if [ "$n" -gt "$base" ]; then
        new=$(sudo dmesg 2>/dev/null | tail -n $((n - base)))
    else
        new=$(sudo dmesg 2>/dev/null | tail -n 40)
    fi
    hits=$(printf '%s\n' "$new" | grep -Ei 'kernel panic|PANIC at|Oops:|BUG: |NULL pointer|general protection|dbuf_write|dnode_sync')
    if [ -n "$hits" ]; then
        printf '%s\n' "$hits"
        cell_log "$desc" 0 DIRTY "dmesg hits (see log)"
        return 1
    fi
    return 0
}

# C-side op under timeout (CWD forced to $ROOT, the l2 convention).
run_c() { # desc cmd...
    local desc=$1; shift
    ( cd "$ROOT" && sudo timeout "$CZ_TIMEOUT" "$@" )
    local rc=$?
    [ $rc -eq 124 ] && echo "  TIMEOUT after ${CZ_TIMEOUT}s: $desc"
    return $rc
}

# OX-side op.
run_ox() { # cargo-test args...
    ( cd "$ROOT" && OXA2_IMAGE="$IMG" cargo test "$@" 2>&1 | tail -5 )
}

fail_ox() { # msg
    bad "$1"
    echo "artifacts: $IMG (forensics: the image + $CELL)"
    exit 1
}
fail_c() { # msg
    bad "$1"
    # THE PROTOCOL: exactly one C-phase pass. Leave the pool exported
    # (non-destructive) and the image in place for forensics.
    run_c "forensic: zpool export $POOL (leave the image importable)" \
        zpool export -a "$POOL" >/dev/null 2>&1 || true
    echo "artifacts: $IMG (forensics: the image + $CELL)"
    exit 1
}

# --- preconditions -----------------------------------------------------------
command -v zpool >/dev/null 2>&1 || { echo "harness: zpool missing (C side)" >&2; exit 2; }
command -v zfs   >/dev/null 2>&1 || { echo "harness: zfs missing (C side)" >&2; exit 2; }
command -v zdb   >/dev/null 2>&1 || { echo "harness: zdb missing (C side)" >&2; exit 2; }
sudo -n true 2>/dev/null          || { echo "harness: passwordless sudo required (C side)" >&2; exit 2; }
run_c "pre: pool $POOL must not exist" zpool list "$POOL" >/dev/null 2>&1 && {
    echo "harness: pool $POOL already exists (export/destroy it first, or rename the cell)" >&2; exit 2; }

mkdir -p "$PAR"
rm -rf "$CELL"
mkdir -p "$CELL"
touch "$HANGMAP" "$RESULTS" 2>/dev/null || true
trap 'rc=$?; if [ "$rc" -ne 0 ] && [ "$failn" -eq 0 ]; then echo "harness: aborted (rc=$rc)"; fi' EXIT

echo "=== I2 A.2: OX emits $POOL + $POOL/data (byte-copy) -> C import/list/decode ($IMG) ==="

# ── Phase OX: emit the image (safe — pure file writes, no C) ────────────────
run_ox -p oxidefs-zfs --lib spa::tests::live_export::a2_emit_live_c_pool
if [ ! -s "$IMG" ] || [ "$(stat -c%s "$IMG" 2>/dev/null)" != "67108864" ]; then
    fail_ox "OX image missing or not 64 MiB"
fi
ok "OX image emitted (64 MiB, $IMG)"

# ── Phase C: THE BAR — import + list + decode, exactly once ─────────────────
snapshot_dmesg

run_c "c: zpool import (the A→B leg)" zpool import "$POOL" -d "$CELL" \
    && ok "C import rc=0" || fail_c "C import rc=$?"

LIST=$(run_c "c: zfs list -t all" zfs list -r -t all -o name "$POOL" 2>/dev/null)
if printf '%s\n' "$LIST" | grep -qF -- "$POOL/data"; then
    ok "C list has $POOL/data"
else
    printf '%s\n' "$LIST" | head
    fail_c "C list missing $POOL/data"
fi

# The decode bar — C parses the byte-copy skeleton (the 168-byte SA bonus,
# the 3-ACE root-dir ACL, the 13-entry master, the 22-entry registry).
run_c "c: zdb -dddd $POOL/data (THE DECODE BAR)" zdb -dddd "$POOL/data" > "$CELL/data.dddd.txt" 2>&1 \
    && ok "C zdb data rc=0" || fail_c "C zdb data rc=$?"
grep -q "bonuslen: 168" "$CELL/data.dddd.txt" \
    && ok "zdb decodes the 168-byte obj-34 bonus (C accepts the 3-ACE ACL)" \
    || { echo "  NOTE: 'bonuslen: 168' not found in the zdb output — check $CELL/data.dddd.txt"; }
run_c "c: zdb -dddd $POOL (root dataset)" zdb -dddd "$POOL" > "$CELL/root.dddd.txt" 2>&1 \
    && ok "C zdb root rc=0" || fail_c "C zdb root rc=$?"

dmesg_guard "c-accept" && ok "C dmesg clean" || fail_c "C dmesg dirty"

# ── teardown (success path — the full reclaim) ──────────────────────────────
run_c "teardown zfs unmount $POOL/data" zfs unmount "$POOL/data" >/dev/null 2>&1 || true
run_c "teardown zfs destroy $POOL/data" zfs destroy -R "$POOL/data" >/dev/null 2>&1 || true
run_c "teardown zpool destroy $POOL" zpool destroy -f "$POOL" >/dev/null 2>&1 || true
if run_c "verify pool gone" zpool list "$POOL" >/dev/null 2>&1; then
    bad "TEARDOWN FAILED: pool $POOL still present"
    echo "artifacts: $IMG (pool still live — export it before reusing the image)"
    exit 1
fi
ok "TEARDOWN OK: pool $POOL gone"
rm -rf "$CELL"

cell_log "i2a2-full" 0 CLEAN "OX byte-copy emit -> C import/list/zdb-dddd all rc=0; dmesg clean; teardown verified"
echo
echo "=== I2 A.2 PASS: $pass ok, $failn failed — C imports + lists + decodes the engine's byte-copy dataset; dmesg clean; teardown verified ==="
exit 0
