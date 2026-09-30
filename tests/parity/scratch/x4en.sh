#!/usr/bin/env bash
# x4en — isolate the oxide X04 ENOSPC: X04-only vs X01+X04, with space traces.
set -u
ROOT=/home/alexander/zfs/oxidefs
OFS=$ROOT/target/debug/ofs
OPOOL=$ROOT/target/debug/opool
export OFS_ROOT=$(mktemp -d /tmp/x4en.XXXXXX)
WORK=$(mktemp -d /tmp/x4enw.XXXXXX)
head -c 8M /dev/urandom > "$WORK/x4-8m.bin"
head -c 2K /dev/urandom > "$WORK/ref2k.bin"
head -c 4K /dev/urandom > "$WORK/ref4k.bin"

trap 'rm -rf "$OFS_ROOT" "$WORK"' EXIT
"$OPOOL" create x4lab --size 64M || exit 1
space() { "$OFS" list x4lab 2>&1 | sed -e 's/[0-9][0-9.]*[KMGTPE]*B\?/N/g' -e 's/[[:space:]]\{1,\}/ /g'; }

echo '== X04 only on a fresh pool =='
"$OFS" create x4lab/fdata && "$OFS" fs format x4lab/fdata --size 64M
"$OFS" fs create x4lab/fdata f.bin
"$OFS" fs write x4lab/fdata f.bin --file "$WORK/x4-8m.bin"
"$OFS" create x4lab/fforce && "$OFS" fs format x4lab/fforce --size 64M
"$OFS" fs create x4lab/fforce g.bin
"$OFS" fs write x4lab/fforce g.bin --file "$WORK/ref2k.bin"
space
"$OFS" send x4lab/fdata -o "$WORK/full" && echo "send rc=0 ($(wc -c < "$WORK/full") bytes)"
"$OFS" receive --target x4lab/fforce -i "$WORK/full"; echo "receive (no -f) rc=$?"
"$OFS" receive -f --target x4lab/fforce -i "$WORK/full"; echo "receive -f rc=$?"
space
"$OFS" destroy x4lab/fforce; "$OFS" destroy x4lab/fdata
space
echo
echo '== then X01 (4M each) and X04 again =='
"$OFS" create x4lab/sdata && "$OFS" fs format x4lab/sdata --size 64M
"$OFS" fs create x4lab/sdata a.bin && "$OFS" fs write x4lab/sdata a.bin --file "$WORK/ref4k.bin"
"$OFS" create x4lab/scopy
"$OFS" send x4lab/sdata -o "$WORK/s1"
"$OFS" receive --target x4lab/scopy -i "$WORK/s1"
space
"$OFS" destroy x4lab/scopy; "$OFS" destroy x4lab/sdata
space
"$OFS" create x4lab/fdata && "$OFS" fs format x4lab/fdata --size 64M
"$OFS" fs create x4lab/fdata f.bin
"$OFS" fs write x4lab/fdata f.bin --file "$WORK/x4-8m.bin"
"$OFS" create x4lab/fforce && "$OFS" fs format x4lab/fforce --size 64M
"$OFS" fs create x4lab/fforce g.bin
"$OFS" fs write x4lab/fforce g.bin --file "$WORK/ref2k.bin"
space
"$OFS" send x4lab/fdata -o "$WORK/full2" && echo "send rc=0"
"$OFS" receive -f --target x4lab/fforce -i "$WORK/full2"; echo "receive -f rc=$?"
space
