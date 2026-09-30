#!/usr/bin/env bash
# X02 isolate (K6-12): the driver writes b.bin AFTER the base send; the probe
# writes it BEFORE. Determine which dimension causes the ETXTBSY by comparing
# the base streams and testing the delta in both orderings.
set -u
S=sudo
ALT=/tmp/x2lab-alt
W=/tmp/x2iso
rm -rf "$W"; mkdir -p "$W"
head -c 4096 /dev/urandom > "$W/a.bin"
head -c 2048 /dev/urandom > "$W/b.bin"

# --- ORDER A (driver order): a.bin -> s1 -> BASE SEND -> b.bin -> DELTA SEND
$S zfs destroy -r x2lab/A 2>/dev/null || true
$S zfs create x2lab/A
$S cp "$W/a.bin" "$ALT/x2lab/A/a.bin"
$S zfs snapshot x2lab/A@s1
$S zfs unmount x2lab/A
$S zfs send --replicate x2lab/A@s1 > "$W/baseA.stream" 2> "$W/baseA.err"
echo "A base send rc=$? bytes=$(wc -c < $W/baseA.stream)"
$S zfs mount x2lab/A
$S cp "$W/b.bin" "$ALT/x2lab/A/b.bin"
$S zfs unmount x2lab/A
$S zfs send -i x2lab/A@s1 x2lab/A > "$W/deltaA.stream" 2> "$W/deltaA.err"
echo "A delta send rc=$? bytes=$(wc -c < $W/deltaA.stream)"

# --- ORDER B (probe order): a.bin -> s1 -> b.bin -> s2 -> BASE SEND -> DELTA SEND
$S zfs destroy -r x2lab/B 2>/dev/null || true
$S zfs create x2lab/B
$S cp "$W/a.bin" "$ALT/x2lab/B/a.bin"
$S zfs snapshot x2lab/B@s1
$S cp "$W/b.bin" "$ALT/x2lab/B/b.bin"
$S zfs snapshot x2lab/B@s2
$S zfs unmount x2lab/B
$S zfs send --replicate x2lab/B@s1 > "$W/baseB.stream" 2> "$W/baseB.err"
echo "B base send rc=$? bytes=$(wc -c < $W/baseB.stream)"
$S zfs send -i x2lab/B@s1 x2lab/B  > "$W/deltaB.stream" 2> "$W/deltaB.err"
echo "B delta send rc=$? bytes=$(wc -c < $W/deltaB.stream)"

echo
echo "=== stream sizes / md5 ==="
for f in baseA baseB deltaA deltaB; do
  printf '%-8s bytes=%-7s md5=%s\n' "$f" "$(wc -c < $W/$f.stream)" "$(md5sum $W/$f.stream | cut -d' ' -f1)"
done
echo "baseA == baseB ? $([ "$(md5sum $W/baseA.stream)" = "$(md5sum $W/baseB.stream)" ] && echo YES || echo NO)"
echo "deltaA == deltaB ? $([ "$(md5sum $W/deltaA.stream)" = "$(md5sum $W/deltaB.stream)" ] && echo YES || echo NO)"

echo
echo "=== ORDER A: receive base then delta (expect ETXTBSY) ==="
$S zfs receive x2lab/dstA < "$W/baseA.stream" 2> "$W/eA1"; echo "baseA recv rc=$?  err:[$(cat $W/eA1)]"
echo "  dstA head files: $(ls $ALT/x2lab/dstA 2>&1 | tr '\n' ' ')"
$S zfs receive x2lab/dstA < "$W/deltaA.stream" 2> "$W/eA2"; echo "deltaA recv rc=$?  err:[$(cat $W/eA2)]"
echo "  dstA head files after: $(ls $ALT/x2lab/dstA 2>&1 | tr '\n' ' ')"
$S zfs list -o name,type -t snapshot x2lab/dstA 2>&1

echo
echo "=== ORDER B: receive base then delta (expect ok) ==="
$S zfs receive x2lab/dstB < "$W/baseB.stream" 2> "$W/eB1"; echo "baseB recv rc=$?  err:[$(cat $W/eB1)]"
echo "  dstB head files: $(ls $ALT/x2lab/dstB 2>&1 | tr '\n' ' ')"
$S zfs receive x2lab/dstB < "$W/deltaB.stream" 2> "$W/eB2"; echo "deltaB recv rc=$?  err:[$(cat $W/eB2)]"
echo "  dstB head files after: $(ls $ALT/x2lab/dstB 2>&1 | tr '\n' ' ')"
$S zfs list -o name,type -t snapshot x2lab/dstB 2>&1

# cleanup
$S zfs destroy -r x2lab/dstA 2>/dev/null || true
$S zfs destroy -r x2lab/dstB 2>/dev/null || true
$S zfs destroy -r x2lab/A 2>/dev/null || true
$S zfs destroy -r x2lab/B 2>/dev/null || true
