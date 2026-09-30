#!/usr/bin/env bash
# Scratch probe (K6-12 X02): find the C working protocol for incremental
# receive onto a replicate-received target.
#   V1: delta onto the replicate-received head   (harness observed ETXTBSY)
#   V2: delta onto a CLONE of the received @s1   (candidate)
set -u
S=sudo
W=/tmp/x2p
rm -rf "$W"; mkdir -p "$W"

$S zfs create x2probe/src
head -c 4096 /dev/urandom > "$W/a.bin"
cp "$W/a.bin" /tmp/x2probe-alt/src/a.bin
$S zfs snapshot x2probe/src@s1
$S zfs unmount x2probe/src
$S zfs send --replicate x2probe/src@s1 > "$W/init.stream"; echo "init send rc=$? size=$(wc -c < "$W/init.stream")"
$S zfs receive x2probe/dst < "$W/init.stream"; echo "init recv rc=$?"
$S zfs list -t snapshot x2probe/dst
echo "guid src@s1=$($S zfs get -H -o value guid x2probe/src@s1)"
echo "guid dst@s1=$($S zfs get -H -o value guid x2probe/dst@s1)"

# delta source data (written after the snapshot)
$S zfs mount x2probe/src
head -c 2048 /dev/urandom > "$W/b.bin"
cp "$W/b.bin" /tmp/x2probe-alt/src/b.bin
$S zfs unmount x2probe/src
$S zfs send -i x2probe/src@s1 x2probe/src > "$W/delta.stream"; echo "delta send rc=$? size=$(wc -c < "$W/delta.stream")"

echo '--- V1: delta onto the replicate-received head (dst) ---'
$S zfs receive x2probe/dst < "$W/delta.stream"; echo "V1 rc=$?"

echo '--- V2: delta onto a clone of dst@s1 ---'
$S zfs destroy -r x2probe/dst
$S zfs receive x2probe/dst2 < "$W/init.stream"; echo "recv2 rc=$?"
$S zfs clone x2probe/dst2@s1 x2probe/cl
echo "clone rc=$?"
$S zfs receive x2probe/cl < "$W/delta.stream"; echo "V2 rc=$?"
ls /tmp/x2probe-alt/cl 2>&1
A_MD5=$(md5sum "$W/a.bin" | cut -d' ' -f1); B_MD5=$(md5sum "$W/b.bin" | cut -d' ' -f1)
[ -f /tmp/x2probe-alt/cl/a.bin ] && echo "cl/a.md5=$(md5sum /tmp/x2probe-alt/cl/a.bin | cut -d' ' -f1) expect=$A_MD5"
[ -f /tmp/x2probe-alt/cl/b.bin ] && echo "cl/b.md5=$(md5sum /tmp/x2probe-alt/cl/b.bin | cut -d' ' -f1) expect=$B_MD5"
