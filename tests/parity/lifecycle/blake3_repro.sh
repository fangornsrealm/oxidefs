#!/usr/bin/env bash
# Manual blake3 repro: C builds a blake3 pool+dataset, writes a 512 KiB
# fixture, exports; OX imports and reads. Captures ALL OX stderr/stdout.
set -u
D=/home/alexander/zfs/oxidefs/tests/parity/lifecycle/results/work/scratch_blake3
BIN=/home/alexander/zfs/oxidefs/target/debug
POOL=scratch_blake3

lc_pattern() {
    local seed="$1" n="$2" i=0
    while [ "$i" -lt "$n" ]; do printf 'lc %s %08d\n' "$seed" "$i"; i=$((i + 1)); done
}

echo "### setup cell"
rm -rf "$D"; mkdir -p "$D/altroot"
dd if=/dev/zero of="$D/leg_0.img" bs=1M count=128 status=none

echo "### C: zpool create"
sudo zpool create -o altroot="$D/altroot" "$POOL" "$D/leg_0.img" || { echo "ZPOOL CREATE FAILED rc=$?"; exit 1; }
echo "### C: zfs create checksum=blake3"
sudo zfs create -o checksum=blake3 "$POOL/data" || { echo "ZFS CREATE FAILED rc=$?"; exit 1; }

mp="$(sudo zfs list -H -o mountpoint "$POOL/data" 2>/dev/null | tr -d '[:space:]')"
echo "### mountpoint: $mp"

echo "### write 512KiB fixture"
payload="$D/fixture.bin"
lc_pattern "feat-checksum-blake3" 524288 > "$payload"
want="$(md5sum "$payload" | cut -d' ' -f1)"
sudo cp "$payload" "$mp/fixture.bin"
got="$(sudo md5sum "$mp/fixture.bin" | cut -d' ' -f1)"
echo "### want=$want got=$got"

echo "### C: zpool export"
sudo zpool export "$POOL"

echo "### OX: opool import"
OFS_ROOT_DIR="$D/oxroot"; mkdir -p "$OFS_ROOT_DIR"
OFS_ROOT="$OFS_ROOT_DIR" "$BIN/opool" import "$POOL" -d "$D"
echo "### import rc=$?"

echo "### OX: ofs fs read (capturing stdout+stderr)"
OFS_ROOT="$OFS_ROOT_DIR" "$BIN/ofs" fs read "$POOL/data" fixture.bin > "$D/oxread.out" 2> "$D/oxread.err"
rc=$?
echo "### read rc=$rc"
echo "===== oxread.err ====="
cat "$D/oxread.err"
echo "===== oxread.out (size) ====="
ls -l "$D/oxread.out"
[ -s "$D/oxread.out" ] && md5sum "$D/oxread.out"
echo "### DONE. cell kept at: $D"
