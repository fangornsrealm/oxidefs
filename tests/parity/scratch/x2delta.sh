#!/usr/bin/env bash
# Scratch: capture the EXACT C `zfs send -i` delta for a two-state dataset and
# dump it, to pin whether unmodified blocks are skipped or emitted as FREE.
set -u
POOL=x2d
ALT=/tmp/x2d-alt
DEV=/tmp/x2d.img
mkdir -p "$ALT"
losetup -f -a >/dev/null 2>&1

cleanup() {
  sudo zfs destroy -r "$POOL" 2>/dev/null || true
  sudo zpool destroy "$POOL" 2>/dev/null || true
  local d; d=$(sudo losetup -j "$DEV" --noheadings 2>/dev/null | awk '{print $1}' | head -1)
  [ -n "$d" ] && sudo losetup -d "$d" 2>/dev/null || true
  rm -f "$IMG" 2>/dev/null || true
  sudo rm -rf "$ALT" 2>/dev/null || true
}
trap cleanup EXIT

IMG=/tmp/x2d.img
truncate -s 256M "$IMG"
DEV=$(sudo losetup -f --show "$IMG")
sudo zpool create -f -o altroot="$ALT" "$POOL" "$DEV"
sudo zfs create -o compression=off -o atime=off "${POOL}/ds"

# State 1: a.bin (300 bytes -> one small block)
printf 'AAAA state1 data pad pad pad pad pad pad pad pad pad pad pad pad pad\n' | sudo tee "${ALT}/${POOL}/ds/a.bin" >/dev/null
sync
sudo zfs snapshot "${POOL}/ds@s1"

# State 2: b.bin (distinct small block) + rewrite dir
printf 'BBBB state2 data pad pad pad pad pad pad pad pad pad pad pad pad pad\n' | sudo tee "${ALT}/${POOL}/ds/b.bin" >/dev/null
sync
sleep 0.2

cd /home/alexander/zfs/oxidefs/tests/parity/scratch
sudo zfs unmount "${POOL}/ds" 2>/dev/null
sudo zfs send "${POOL}/ds@s1"  > base.bin   2>base.err   || { echo "BASE FAIL"; cat base.err; }
sudo zfs send -i "${POOL}/ds@s1" "${POOL}/ds" > delta.bin 2>delta.err || { echo "DELTA FAIL"; cat delta.err; }
sudo zfs send "${POOL}/ds" > head.bin 2>head.err || { echo "HEAD FAIL"; cat head.err; }

echo "===== BASE (full of @s1) ====="
python3 streamdump.py base.bin
echo "===== DELTA (-i @s1) ====="
python3 streamdump.py delta.bin
echo "===== HEAD (full of head) ====="
python3 streamdump.py head.bin
echo "===== md5 ====="
sudo md5sum "${ALT}/${POOL}/ds/a.bin" "${ALT}/${POOL}/ds/b.bin"
sudo zfs list -t all "${POOL}/ds" 2>&1
