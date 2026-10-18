#!/usr/bin/env bash
# Differential leg B — OxideFS (engine) only.
#
# Replays the SAME sequence as the C leg (64MiB x 2-leg mirror, `data`
# dataset, one 4MiB file, scrub -w) using the OxideFS CLI, on FRESH files.
# No C import (importing an oxide pool with C is the known-panic path and is
# intentionally NOT exercised here).
#
# Follows the known-good P07 oxide sequence (tests/parity/p07_scrub.sh) so the
# on-disk layout matches how p07x was actually built.
#
# Artifacts:
#   scratch/ox/o_a.img  scratch/ox/o_b.img        (post-scrub)
#   scratch/ox/freeze/o_a.img  scratch/ox/freeze/o_b.img  (frozen copies)
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BIN="$ROOT/target/release"
OPOOL="$BIN/opool"
OFS="$BIN/ofs"
S="$ROOT/scratch/ox"
OFS_ROOT="$S/ooroot"
mkdir -p "$S" "$OFS_ROOT" "$S/freeze"

DEV_A="$S/o_a.img"
DEV_B="$S/o_b.img"
REF="$S/ref.bin"
POOL="pdiff"

cleanup() {
    # Per P07 note: do NOT call `opool destroy` (it can panic / corrupt the
    # engine registry). Wipe the scratch root instead.
    rm -rf "$OFS_ROOT" 2>/dev/null || true
}
trap cleanup EXIT

step() { printf '\n=== %s\n' "$*"; }
run() { # desc cmd...
    local desc="$1"; shift
    local out rc
    out="$("$@" 2>"$S/err.txt")"; rc=$?
    printf '    [rc=%s] %s\n' "$rc" "$desc"
    [ $rc -ne 0 ] && printf '    stderr: %s\n' "$(cat "$S/err.txt")"
    return $rc
}

export OFS_ROOT

step "fresh 64MiB legs"
rm -f "$DEV_A" "$DEV_B"
truncate -s 64M "$DEV_A"; truncate -s 64M "$DEV_B"

step "opool create mirror"
run "create" "$OPOOL" create "$POOL" "$DEV_A" "$DEV_B" --mirror || exit 1

step "ofs create dataset + 4MiB file"
run "zfs create" "$OFS" create "$POOL/data" || exit 1
run "fs format" "$OFS" fs format "$POOL/data" --size 64M || exit 1
head -c 4M /dev/urandom > "$REF"
REF_MD5="$(md5sum "$REF" | cut -d' ' -f1)"
run "fs create file" "$OFS" fs create "$POOL/data" file.bin || exit 1
run "fs write 4MiB" "$OFS" fs write "$POOL/data" file.bin --file "$REF" || exit 1

step "opool scrub -w"
run "scrub -w" "$OPOOL" scrub "$POOL" -w
run "status" "$OPOOL" status "$POOL"

step "freeze images (post-scrub state)"
cp "$DEV_A" "$S/freeze/o_a.img"
cp "$DEV_B" "$S/freeze/o_b.img"
printf '    frozen: %s\n' "$S/freeze"

step "read-back verify (md5 of the 4MiB file)"
GOT_MD5="$("$OFS" fs read "$POOL/data" file.bin 2>/dev/null | md5sum | cut -d' ' -f1)"
printf '    ref=%s got=%s\n' "$REF_MD5" "$GOT_MD5"
[ "$REF_MD5" = "$GOT_MD5" ] && printf '    md5 OK\n' || printf '    md5 MISMATCH\n'

printf '\nOXIDE-LEG COMPLETE\n'
exit 0
