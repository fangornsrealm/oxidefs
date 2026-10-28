#!/usr/bin/env bash
# l3x_clone_destroy.sh — O11 P2.2 L3x acceptance (99.08 §2 Phase 2 / §4 P4.2):
# the cross-backend clone-destroy bar, crash-safe.
#
#   C creates a fresh pool with head + origin snapshot + clone (the C
#   golden), exports it; OX imports it, DESTROYS THE CLONE (the L3 op —
#   OX's C-parity destroy path: G2/G3/G6/G7 + the D5 (O10) clone
#   bookkeeping), and exports it; C re-imports (the bar — pre-fix this
#   failed with "cannot import: insufficient replicas" (EZFS_CKSUM), the
#   L3 corruption class), verifies `zfs list -r` (origin + snap present,
#   clone gone), reads the origin data (checksum clean — the shared
#   blocks OX must NOT have freed, B2), then C destroys the origin
#   (snap + head, rc=0) and `zpool destroy` reclaims the pool; dmesg
#   stays clean the whole way.
#
# Hard safety rules (matrix.sh protocol, never relax):
#   * EVERY C-side op runs under `timeout 30` (CZ_TIMEOUT).
#   * The cell is fresh and disposable (pool `l3x` — never a control
#     pool: ctest/ctest2, l3c2, o10v, o10v2 are untouched).
#   * After the C phases: `dmesg` is grepped for
#     kernel panic|PANIC at|Oops|BUG|NULL pointer|general protection
#     |dbuf_write|dnode_sync (the fork's kernel-panic banner is
#     `PANIC at <func> (<file>:<line>): "<msg>"`, which the plain
#     `kernel panic` pattern misses); a HIT fails the cell.
#   * Every cell op is appended to hangmap.md + results.tsv.
#   * On failure the images + OFS_ROOT are LEFT for forensics (paths
#     printed); on success the scratch cell is torn down.
#   * The vdev is a plain FILE (like the l3c2 / O10 L3 evidence pools):
#     C creates the pool over the image file and OX opens the same file
#     — a loop device would be root-owned and unreadable by the OX user.
#     (64 MiB: C kernel vdev.c:2289 rejects leaves < SPA_MINDEVSIZE,
#      no force bypass.)
#
# Usage:  l3x_clone_destroy.sh
# Exit:   0 PASS, 1 FAIL, 2 harness error.
set -u

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)   # repo root
PAR=$ROOT/scratch/parity
CELL=$PAR/o11x                      # fresh disposable cell dir
OXROOT=$PAR/o11x_ofsroot            # throwaway OX OFS_ROOT for this cell
ALTROOT=$CELL/altroot               # C altroot (data reads)
VDEV=$CELL/l3x.img                  # the C vdev image (64 MiB, = SPA_MINDEVSIZE)
POOL=l3x
CZ_TIMEOUT=30
LEG_BYTES=67108864                  # 64 MiB (C kernel vdev.c:2289 rejects < 64 MiB, no force bypass)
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
    printf '| %s | l3x | %s | %s | %s | %s | %s |\n' \
        "$(ts)" "$op" "$VDEV" "$rc" "$dm" "$note" >> "$HANGMAP"
    printf '%s\tl3x\t%s\t%s\t%s\t%s\n' "$(ts)" "$op" "$VDEV" "$rc" "$dm" >> "$RESULTS"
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

# C-side op under timeout (CWD forced to $ROOT: OX/C pool vdevs are stored
# as paths relative to $ROOT, the importer resolves them against CWD).
run_c() { # desc cmd...
    local desc=$1; shift
    ( cd "$ROOT" && sudo timeout "$CZ_TIMEOUT" "$@" )
    local rc=$?
    [ $rc -eq 124 ] && echo "  TIMEOUT after ${CZ_TIMEOUT}s: $desc"
    return $rc
}

# OX-side op (CWD forced to $ROOT for the relative vdev path).
run_ox() { # bin args...
    ( cd "$ROOT" && OFS_ROOT="$OXROOT" "$ROOT/target/release/$@" )
}

teardown() {
    # On success the C2 phase already ran `zpool destroy` (the reclaim bar);
    # on FAILURE the artifacts must stay importable for forensics, so the
    # best we may do is a non-destructive export (no-op if already exported).
    if [ "$failn" -eq 0 ]; then
        run_c "teardown zpool destroy $POOL" zpool destroy "$POOL" >/dev/null 2>&1 || true
    else
        run_c "teardown zpool export $POOL" zpool export "$POOL" >/dev/null 2>&1 || true
    fi
}

# --- preconditions -----------------------------------------------------------
command -v zpool >/dev/null 2>&1 || { echo "harness: zpool missing (C side)" >&2; exit 2; }
command -v zfs   >/dev/null 2>&1 || { echo "harness: zfs missing (C side)" >&2; exit 2; }
sudo -n true 2>/dev/null          || { echo "harness: passwordless sudo required (C side)" >&2; exit 2; }
[ -x "$ROOT/target/release/opool" ] || { echo "harness: release opool missing (cargo build --release -p opool)" >&2; exit 2; }
[ -x "$ROOT/target/release/ofs"   ] || { echo "harness: release ofs missing (cargo build --release -p ofs)" >&2; exit 2; }
run_c "pre: pool $POOL must not exist" zpool list "$POOL" >/dev/null 2>&1 && {
    echo "harness: pool $POOL already exists (destroy it or rename the cell)" >&2; exit 2; }

rm -rf "$CELL" "$OXROOT"
mkdir -p "$CELL" "$OXROOT"
dd if=/dev/zero of="$VDEV" bs=1M count=$((LEG_BYTES / 1048576)) status=none
trap teardown EXIT

echo "=== O11 P2.2 L3x: C create -> OX clone destroy -> C accept+destroy ($POOL, $(($LEG_BYTES / 1048576)) MiB) ==="

# ── Phase C1: the C golden (head + origin snap + clone) ─────────────────────
snapshot_dmesg
run_c "c: zpool create"  zpool create -o altroot="$ALTROOT" "$POOL" "$VDEV" \
    && ok "C create rc=0" || { bad "C create rc=$?"; exit 1; }
run_c "c: zfs create data" zfs create "$POOL/data" && ok "C create data rc=0" \
    || { bad "C create data"; exit 1; }
# 1 MiB of payload into the head (the origin snapshot carries it; the clone
# shares those blocks — the B2 survival set). The altroot tree is root-owned
# (created by zpool), so the write runs as sudo.
sudo dd if=/dev/urandom of="$ALTROOT/$POOL/data/f" bs=1M count=1 status=none \
    || { echo "harness: payload write to $ALTROOT failed" >&2; exit 2; }
REF_MD5=$(md5sum "$ALTROOT/$POOL/data/f" | cut -d' ' -f1)
run_c "c: zfs snapshot @o" zfs snapshot "$POOL/data@o" \
    && ok "C snapshot rc=0" || { bad "C snapshot"; exit 1; }
run_c "c: zfs clone @o -> data/c" zfs clone "$POOL/data@o" "$POOL/data/c" \
    && ok "C clone rc=0" || { bad "C clone"; exit 1; }
run_c "c: zpool sync (quiesce)" zpool sync "$POOL" \
    && ok "C sync rc=0" || { bad "C sync"; exit 1; }
run_c "c: zpool export" zpool export "$POOL" \
    && ok "C export rc=0" || { bad "C export"; exit 1; }
dmesg_guard "c1-create" && ok "C1 dmesg clean" || { bad "C1 dmesg"; exit 1; }

# ── Phase OX: import, list, DESTROY THE CLONE, export ───────────────────────
out=$(run_ox opool import "$POOL" -d "$CELL"); rc=$?
if [ $rc -eq 0 ]; then ok "OX import rc=0"; else
    echo "$out"; bad "OX import rc=$rc"; echo "artifacts: $CELL $OXROOT (loop detached on exit)"; exit 1; fi
out=$(run_ox ofs list --pool "$POOL" --snaps -o name); rc=$?
for needle in "$POOL/data" "$POOL/data@o" "$POOL/data/c"; do
    if printf '%s\n' "$out" | grep -qF -- "$needle"; then ok "OX list has $needle"; else
        echo "$out"; bad "OX list missing $needle"; echo "artifacts: $CELL $OXROOT"; exit 1; fi
done
# THE L3 OP: OX destroys the clone (exercises the O11 C-parity destroy path:
# release_destruction first, D5 clone bookkeeping, G6/G7 free-set discipline).
out=$(run_ox ofs destroy "$POOL/data/c"); rc=$?
if [ $rc -eq 0 ]; then ok "OX destroy clone rc=0 (L3 op)"; else
    echo "$out"; bad "OX destroy clone rc=$rc"; echo "artifacts: $CELL $OXROOT"; exit 1; fi
out=$(run_ox opool export "$POOL"); rc=$?
if [ $rc -eq 0 ]; then ok "OX export rc=0"; else
    echo "$out"; bad "OX export rc=$rc"; echo "artifacts: $CELL $OXROOT"; exit 1; fi

# ── Phase C2: THE BAR — C re-import + list + read + C destroys the origin ───
snapshot_dmesg
run_c "c: zpool import (THE BAR)" zpool import "$POOL" -d "$CELL" \
    && ok "C import rc=0 (L3 bar)" || { bad "C import rc=$? (L3 bar FAILED)"; \
    echo "artifacts: $CELL $OXROOT (forensics: decode_mos.py over $VDEV)"; exit 1; }

# NOTE: plain `zfs list -r` does NOT enumerate snapshots (this build: no
# -s flag; types come from -t). `-t all` lists filesystems + snapshots,
# and the head check is anchored exactly (substring 'l3x/data' would also
# match 'l3x/data@o').
out=$(run_c "c: zfs list -t all" zfs list -r -t all -o name "$POOL"); rc=$?
if [ $rc -ne 0 ]; then echo "$out"; bad "C zfs list rc=$rc"; exit 1; fi
printf '%s\n' "$out" | grep -qE "^$POOL/data$" && ok "C list: origin head present" \
    || { bad "C list: origin head GONE"; exit 1; }
printf '%s\n' "$out" | grep -qF -- "$POOL/data@o" && ok "C list: origin snap present" \
    || { bad "C list: origin snap GONE"; exit 1; }
if printf '%s\n' "$out" | grep -qF -- "$POOL/data/c"; then bad "C list: clone STILL PRESENT"; exit 1; \
    else ok "C list: clone gone"; fi

# THE BAR read: the origin data must survive (the shared blocks OX must
# NOT have freed, B2). Read through the dataset's actual mountpoint: the
# fork's `altroot` is a NON-persistent property (module/zfs/spa.c:10370-
# 10375 — "set temporarily at creation or import time"), so after the
# re-import it is gone and the `$ALTROOT` tree does not exist (an empty
# `cat` md5s to d41d8cd98f00b204e9800998ecf8427e — the pre-fix failure
# signature; the C→C control pool reproduced it, exonerating OX).
# NOTE: this fork's `zfs list` supports only [-Hp] [-j] [-r|-d max]
# [-o ...] (cmd/zfs/zfs_main.c:322 — NO -n flag); -H suppresses the
# header and prints fields raw, tab-separated.
MP=$(run_c "c: zfs list mp" zfs list -H -o mountpoint "$POOL/data" | tr -d '[:space:]')
MNT=$(run_c "c: zfs list mounted" zfs list -H -o mounted "$POOL/data" | tr -d '[:space:]')
[ "$MNT" = "yes" ] || run_c "c: zfs mount" zfs mount "$POOL/data" >/dev/null 2>&1
out=$(sudo cat "$MP/f" 2>/dev/null | md5sum | cut -d' ' -f1)
[ -n "$MP" ] && [ "$out" = "$REF_MD5" ] && ok "origin data read-back md5 clean (shared blocks survived)" \
    || { bad "origin data md5 mismatch (mp: ${MP:-unmounted}, got: ${out:-unreadable}, want: $REF_MD5)"; exit 1; }

run_c "c: zfs destroy origin snap" zfs destroy "$POOL/data@o" \
    && ok "C destroy origin snap rc=0" || { bad "C destroy origin snap rc=$?"; exit 1; }
run_c "c: zfs destroy head" zfs destroy "$POOL/data" \
    && ok "C destroy head rc=0" || { bad "C destroy head rc=$?"; exit 1; }
run_c "c: zpool destroy (full reclaim)" zpool destroy "$POOL" \
    && ok "C zpool destroy rc=0" || { bad "C zpool destroy rc=$?"; exit 1; }

dmesg_guard "c2-accept" && ok "C2 dmesg clean" || { bad "C2 dmesg"; exit 1; }

# ── roll-up + teardown ───────────────────────────────────────────────────────
cell_log "l3x-full" 0 CLEAN "C->OX->C clone destroy: import/list/read/origin-destroy/pool-destroy all rc=0"
rm -rf "$CELL" "$OXROOT"
echo
echo "=== L3x PASS: $pass ok, $failn failed — C accepts the OX clone destroy; origin intact; C destroys the origin; dmesg clean ==="
exit 0
