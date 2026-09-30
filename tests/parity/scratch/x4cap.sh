#!/usr/bin/env bash
# x4cap — raw space accounting for the oxide X04 -f ENOSPC.
set -u
ROOT=/home/alexander/zfs/oxidefs
OFS=$ROOT/target/debug/ofs
OPOOL=$ROOT/target/debug/opool
export OFS_ROOT=$(mktemp -d /tmp/x4cap.XXXXXX)
WORK=$(mktemp -d /tmp/x4capw.XXXXXX)
head -c 8M /dev/urandom > "$WORK/x4-8m.bin"
trap 'rm -rf "$OFS_ROOT" "$WORK"' EXIT
"$OPOOL" create x4cap --size 64M || exit 1
L() { echo "--- $*"; "$OFS" list x4cap 2>&1; }
L "fresh pool"
"$OFS" create x4cap/fdata
L "after create fdata"
"$OFS" fs format x4cap/fdata --size 64M
L "after format --size 64M"
"$OFS" fs create x4cap/fdata f.bin
"$OFS" fs write x4cap/fdata f.bin --file "$WORK/x4-8m.bin"
L "after 8M write"
"$OFS" create x4cap/fforce
"$OFS" fs format x4cap/fforce --size 64M
"$OFS" fs create x4cap/fforce g.bin
head -c 2K /dev/urandom > "$WORK/r2k.bin"
"$OFS" fs write x4cap/fforce g.bin --file "$WORK/r2k.bin"
L "after 2K write to fforce"
"$OFS" send x4cap/fdata -o "$WORK/full" && L "after send"
"$OFS" receive -f --target x4cap/fforce -i "$WORK/full"; echo "receive -f rc=$?"
L "after receive -f"
# What's the pool's actual free space?
"$OPOOL" list 2>&1 || "$OFS" list x4cap 2>&1
