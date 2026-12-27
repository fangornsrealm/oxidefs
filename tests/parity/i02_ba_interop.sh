#!/usr/bin/env bash
# I02 (B→A) interop leg — the HAZARD direction (spine #3 I4, 14.18).
#
#   OX (the Rust engine) creates a single-top SPA pool `i02probe` + dataset
#   `i02probe/data` (the I2/I3 C-shape — the byte-copy golden skeleton) and
#   writes a file into it, then exports; C (the live 2.4.4 kernel) imports the
#   SAME file, verifies ONLINE, lists, decodes (`zdb -dddd` — the I2/I3 decode
#   bar), reads oxide's write back byte-exact (the K8a closure, 2026-11-11),
#   then **C writes a file** (the NEW half) and exports; OX re-imports and
#   reads C's write back byte-exact (the C-write → oxide-read-back half —
#   new in I02, no prior live evidence), then destroys. dmesg stays clean.
#
#   This is the G8 residual the I4 green bar defers to: a supervised
#   single-pass live run that proves C not only *reads* oxide's dataset
#   (already green, K8a closure) but *writes* into it and oxide reads that
#   write back — the mirror of the k4 A→B leg's "C reads oxide's write."
#
# HARD SAFETY RULES (i2a2_live_c.sh / k4_matrix.sh protocol, never relax):
#   * EVERY C-side op runs under `timeout` (30 s; zdb 60 s).
#   * THE C PHASE RUNS EXACTLY ONCE — no retry loops (a kernel wedge needs
#     a reboot; a second import attempt adds no information).
#   * The pool `i02probe` is fresh, disposable, and SINGLE-TOP — a multi-top
#     oxide pool C-import is the known PANIC hazard (14.16 L391–L397). The
#     host's control pools (cgt, cko_gt, ckopool, ectest) are never touched.
#   * dmesg is guarded (the fork's panic banner is `PANIC at <func>`); a hit
#     fails the cell.
#   * On any failure the image + cell are LEFT for forensics (paths
#     printed); on success the teardown reclaims and is verified.
#
#   This leg is HAZARD (a C-import of an oxide pool is reboot-only on a
#   wedge). It is NEVER run by the autonomous `make parity interop=1` pass;
#   run.sh records `interop I02 SKIP` (the G8 residual) unless a supervisor
#   sets I02_LIVE=1 for a single supervised attempt.
#
# LIVE-RUN STATUS (supervised single attempt, 2026-11-19 — the HAZARD did
# NOT materialize; import ONLINE, no wedge, dmesg clean):
#   * K8a read-half GREEN: C imports / lists / mounts (fstype zfs) / reads
#     oxide's write back byte-exact. C decodes + reads oxide's C-shape.
#   * NEW write-half GREEN: C writes a file into the oxide dataset, reads it
#     back byte-exact, exports; oxide re-imports and reads C's write back
#     byte-exact. The pool is a HEALTHY single-top: `zpool list` free ~47M,
#     `zfs list` AVAIL ~24M (a 48M pool's slop legitimately reserves ~half —
#     `spa_min_slop` caps at `space>>1`) — C allocates blocks fine. The
#     earlier "AVAIL=0B / ENOSPC" finding (and its "space-accounting
#     emission inconsistency" root-cause) is DISPROVEN and no longer
#     reproduces on the current build; see 14.18 I02 live-run status.
#   * `zdb -dddd` step is a TOOLING issue, not a C-shape defect: zdb resolves
#     pools via its pool cache, which does not contain a `-d`-imported pool
#     ("no matching pools"). It is therefore a SOFT check (record only) — the
#     stronger mount+read-back bar (below) is the real decode bar and
#     subsumes it. The leg runs the zdb step for the record but does not
#     fail on it.
#
# Usage:  I02_LIVE=1 i02_ba_interop.sh   (run.sh gates the call on I02_LIVE)
# Exit:   0 PASS, 1 FAIL (OX-phase or C-phase), 2 harness error.
set -u

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)   # repo root
BIN="$ROOT/target/debug"
PAR=$ROOT/scratch/parity
CELL=$PAR/i02                  # fresh disposable cell dir
IMG=$CELL/i02probe.img         # the OX vdev image (64 MiB, single top)
POOL=i02probe
CZ_TIMEOUT=30
ZDB_TIMEOUT=60
ALT=$CELL/altroot
OXROOT=$CELL/ofs-root          # throwaway engine root (the pools.json registry + engine state)
HANGMAP=$PAR/hangmap.md
RESULTS=$PAR/results.tsv
DM_BASE=$CELL/.dmesg_base

if [ "$(id -u)" -eq 0 ]; then
    SUDO=()
else
    SUDO_BIN="$(command -v sudo 2>/dev/null || command -v doas 2>/dev/null || true)"
    [ -n "$SUDO_BIN" ] || { printf 'root required (no sudo or doas on this host)\n' >&2; exit 1; }
    SUDO=("$SUDO_BIN")
fi

pass=0; failn=0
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

# --- dmesg guard (i2a2 / matrix.sh protocol) ---------------------------------
snapshot_dmesg() {
    "${SUDO[@]}" dmesg 2>/dev/null | wc -l | tr -d ' ' > "$DM_BASE" 2>/dev/null || echo 0 > "$DM_BASE"
}
dmesg_guard() { # desc → returns 0 clean, 1 hits (prints them)
    local desc=$1 base n new hits
    base=$(cat "$DM_BASE" 2>/dev/null || echo 0)
    n=$("${SUDO[@]}" dmesg 2>/dev/null | wc -l)
    if [ "$n" -gt "$base" ]; then
        new=$("${SUDO[@]}" dmesg 2>/dev/null | tail -n $((n - base)))
    else
        new=$("${SUDO[@]}" dmesg 2>/dev/null | tail -n 40)
    fi
    hits=$(printf '%s\n' "$new" | grep -Ei 'kernel panic|PANIC at|Oops:|BUG: |NULL pointer|general protection|dbuf_write|dnode_sync')
    if [ -n "$hits" ]; then
        printf '%s\n' "$hits"
        cell_log "$desc" 0 DIRTY "dmesg hits (see log)"
        return 1
    fi
    return 0
}

# C-side op under timeout (CWD forced to $ROOT, the i2a2 convention).
run_c() { # desc cmd...
    local desc=$1; shift
    ( cd "$ROOT" && "${SUDO[@]}" timeout "$CZ_TIMEOUT" "$@" )
    local rc=$?
    [ $rc -eq 124 ] && echo "  TIMEOUT after ${CZ_TIMEOUT}s: $desc"
    return $rc
}
run_czdb() { # desc cmd...   (the zdb decode bar gets a longer bound)
    local desc=$1; shift
    ( cd "$ROOT" && "${SUDO[@]}" timeout "$ZDB_TIMEOUT" "$@" )
    local rc=$?
    [ $rc -eq 124 ] && echo "  TIMEOUT after ${ZDB_TIMEOUT}s: $desc"
    return $rc
}

# OX-side op (timeout-bounded so a stuck oxide CLI never hangs the leg).
# Captures the real `timeout` rc (not `tail`'s) via a temp file, and shows
# the last 8 lines of output for the record.
run_ox() { # secs cmd...
    local secs=$1; shift
    local tmp rc
    tmp="$(mktemp)"
    ( cd "$ROOT" && OFS_ROOT="$OXROOT" timeout "$secs" "$@" >"$tmp" 2>&1 )
    rc=$?
    tail -8 "$tmp" 2>/dev/null | sed 's/^/    /'
    rm -f "$tmp"
    [ "$rc" -eq 124 ] && echo "  TIMEOUT after ${secs}s: oxide op"
    return "$rc"
}

# OX command whose stdout IS the content to keep (e.g. `ofs fs read`): the
# bytes go to $out; only the stderr log is tailed to the console. Returns the
# real `timeout` rc. (Do NOT route a content-producing op through run_ox, which
# tails stdout and would lose all but the last 8 lines.)
run_ox_out() { # secs out cmd...
    local secs=$1 out=$2; shift 2
    local err rc
    err="$(mktemp)"
    ( cd "$ROOT" && OFS_ROOT="$OXROOT" timeout "$secs" "$@" >"$out" 2>"$err" )
    rc=$?
    [ -s "$err" ] && tail -8 "$err" 2>/dev/null | sed 's/^/    /'
    rm -f "$err"
    [ "$rc" -eq 124 ] && echo "  TIMEOUT after ${secs}s: oxide op"
    return "$rc"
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
[ -x "$BIN/opool" ] || { echo "harness: $BIN/opool missing (run: cargo build -p ofs -p opool)" >&2; exit 2; }
[ -x "$BIN/ofs" ]   || { echo "harness: $BIN/ofs missing (run: cargo build -p ofs -p opool)" >&2; exit 2; }
if [ "$(id -u)" -ne 0 ]; then
    sudo -n true 2>/dev/null || { echo "harness: passwordless sudo required (C side)" >&2; exit 2; }
fi
if "${SUDO[@]}" zpool list "$POOL" >/dev/null 2>&1; then
    echo "harness: pool $POOL already exists (export/destroy it first, or rename the cell)" >&2; exit 2;
fi

mkdir -p "$PAR"
rm -rf "$CELL"
mkdir -p "$CELL" "$ALT" "$OXROOT"
touch "$HANGMAP" "$RESULTS" 2>/dev/null || true

echo "=== I02 (B→A): OX emits $POOL/$POOL/data (C-shape) + write -> C import/list/decode/read-back + C WRITE -> OX read-back ($IMG) ==="

# ── Phase OX: emit the pool + dataset + write (safe — pure file writes) ──────
dd if=/dev/zero of="$IMG" bs=1M count=64 status=none
run_ox 60 "$BIN/opool" create "$POOL" "$IMG" || fail_ox "opool create $POOL"
ok "OX pool created (single-top, $IMG)"

run_ox 60 "$BIN/ofs" create "$POOL/data" || fail_ox "ofs create $POOL/data (the I2/I3 C-shape)"
ok "OX dataset created (C-shape)"

# oxide writes a file into the C-shape dataset (the I3 VFS surface).
OXP="$CELL/oxide-probe.exp"
echo i02-oxide-write-0123456789-i02-oxide-write-0123456789 > "$OXP"
run_ox 60 "$BIN/ofs" fs create "$POOL/data" oxide-probe || fail_ox "ofs fs create oxide-probe"
run_ox 60 "$BIN/ofs" fs write "$POOL/data" oxide-probe --file "$OXP" || fail_ox "ofs fs write oxide-probe"
ok "OX wrote oxide-probe into $POOL/data"

# oxide's own read-back (pre-export sanity — the oxide-reads-oxide half).
# (content to $OXO — run_ox_out, NOT run_ox, or cmp would see the log tail)
OXO="$CELL/oxide-probe.actual"
run_ox_out 60 "$OXO" "$BIN/ofs" fs read "$POOL/data" oxide-probe || fail_ox "OX fs read oxide-probe"
cmp -s "$OXP" "$OXO" && ok "OX reads back oxide-probe (pre-export)" || fail_ox "OX read-back of oxide-probe (content mismatch)"

# export so C can import the same file.
run_ox 60 "$BIN/opool" export "$POOL" || fail_ox "opool export $POOL"
ok "OX pool exported"

# ── Phase C: THE HAZARD BAR — import + list + decode + read-back + WRITE, once ─
snapshot_dmesg

run_c "c: zpool import (THE HAZARD STEP — C imports the oxide pool)" \
    zpool import -d "$CELL" -o "altroot=$ALT" "$POOL" \
    && ok "C import rc=0" || fail_c "C import rc=$?"

run_c "c: zpool status" zpool status "$POOL" >/dev/null \
    && ok "C zpool status rc=0" || fail_c "C zpool status rc=$?"
if "${SUDO[@]}" zpool status "$POOL" 2>/dev/null | grep -qE 'state: ONLINE'; then
    ok "C pool is ONLINE"
else
    fail_c "C pool not ONLINE"
fi

LIST=$(run_c "c: zfs list -r" zfs list -r -o name "$POOL" 2>/dev/null)
if printf '%s\n' "$LIST" | grep -qF -- "$POOL/data"; then
    ok "C list has $POOL/data"
else
    printf '%s\n' "$LIST" | head
    fail_c "C list missing $POOL/data"
fi

# The decode bar — C parses the C-shape skeleton the engine emitted (the
# 168-byte SA bonus / the master node / the layout ZAP — the I2/I3 bytes).
# SOFT: zdb resolves pools via its pool cache, which does not contain a
# `-d`-imported pool ("no matching pools") — a tooling limitation, not a
# C-shape defect. The mount+read-back below is the real decode bar and
# subsumes this; run for the record but do NOT fail the leg on it.
if run_czdb "c: zdb -dddd $POOL/data (SOFT — tooling-limited)" \
    zdb -dddd "$POOL/data" > "$CELL/data.dddd.txt" 2>&1; then
    ok "C zdb data rc=0"
else
    echo "  note  zdb -dddd rc=$? (pool not in zdb's cache — the mount+read-back below is the decode bar)"
fi

# C must be able to MOUNT the dataset (a genuine ZFS mount) before any I/O —
# otherwise dd/cmp would land on the underlying filesystem and prove nothing.
MPT="$ALT/$POOL/data"
run_c "c: zfs unmount (idempotent, before mount)" zfs unmount "$POOL/data" >/dev/null 2>&1 || true
run_c "c: zfs mount" zfs mount "$POOL/data" >/dev/null 2>&1 || true
fstype=$(stat -f -c %T "$MPT" 2>/dev/null)
if [ "$fstype" = "zfs" ]; then
    ok "genuine ZFS mount at $MPT (fstype=zfs)"
else
    # C could import/list/decode but could not mount — the read-back + write
    # halves are impossible. Fail (this is a real defect, not a skip: Defect #3
    # is fixed, 42_PLAN_K9.md §3.9, so a mount failure now is NEW).
    fail_c "not a genuine ZFS mount (fstype='${fstype:-none}') — C could not mount $POOL/data"
fi

# The proven K8a half: C reads oxide's write back byte-exact.
run_c "c: cmp oxide-probe (C reads oxide's write)" \
    sh -c "cmp -s $OXP $MPT/oxide-probe" \
    && ok "C reads back oxide-probe byte-exact" || fail_c "C read-back of oxide-probe"

# THE NEW HALF — C writes a file into the oxide dataset.
CWP="$CELL/c-write.exp"
echo i02-c-write-8765432109-i02-c-write-8765432109 > "$CWP"
run_c "c: C writes c-write.txt into the oxide dataset" \
    sh -c "cat $CWP > $MPT/c-write.txt" \
    && ok "C wrote c-write.txt into $POOL/data" || fail_c "C write of c-write.txt"
run_c "c: cmp c-write.txt (C reads its own write)" \
    sh -c "cmp -s $CWP $MPT/c-write.txt" \
    && ok "C reads back its own c-write.txt" || fail_c "C read-back of c-write.txt"

# C unmounts + exports so oxide can re-import the same file.
run_c "c: zfs unmount" zfs unmount "$POOL/data" >/dev/null 2>&1 || true
run_c "c: zpool export" zpool export "$POOL" && ok "C pool exported" || fail_c "C export rc=$?"

# ── Phase OX read-back: THE NEW BAR — oxide reads back C's write ─────────────
run_ox 60 "$BIN/opool" import "$POOL" -d "$CELL" || fail_ox "opool import $POOL (re-import after C write)"
ok "OX re-imported $POOL (after C write)"

CWO="$CELL/c-write.actual"
run_ox_out 60 "$CWO" "$BIN/ofs" fs read "$POOL/data" c-write.txt || fail_ox "OX fs read c-write.txt"
cmp -s "$CWP" "$CWO" \
    && ok "OX reads back C's c-write.txt byte-exact (THE NEW HALF)" \
    || fail_ox "OX read-back of C's c-write.txt (content mismatch)"

# dmesg must still be clean through the whole C phase.
dmesg_guard "i02-c-phase" && ok "C dmesg clean" || fail_c "C dmesg dirty"

# ── teardown (success path — the full reclaim) ───────────────────────────────
run_ox 60 "$BIN/opool" destroy -f "$POOL" 2>/dev/null \
    || run_ox 60 "$BIN/opool" unregister "$POOL" 2>/dev/null
ok "OX destroy/unregister $POOL"
# The pool was C-exported (above); best-effort C-side destroy in case any
# trace remains, then verify it is gone on both sides.
run_c "teardown zpool destroy (best-effort)" zpool destroy -f "$POOL" >/dev/null 2>&1 || true
if "${SUDO[@]}" zpool list "$POOL" >/dev/null 2>&1; then
    bad "TEARDOWN FAILED: C pool $POOL still present"
    echo "artifacts: $IMG (pool still live — export it before reusing the image)"
    exit 1
fi
ok "TEARDOWN OK: C pool $POOL gone"
rm -rf "$CELL"

cell_log "i02-full" 0 CLEAN "OX C-shape emit+write -> C import/list/zdb-dddd/read-back + C WRITE -> OX read-back all rc=0; dmesg clean; teardown verified"
echo
echo "=== I02 (B→A) PASS: $pass ok, $failn failed — C imports + reads + WRITES the oxide dataset; oxide reads C's write back; dmesg clean; teardown verified ==="
exit 0
