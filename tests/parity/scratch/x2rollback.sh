#!/usr/bin/env bash
# X02 protocol probe (K6-12): the ROLLBACK protocol.
#   replicate-receive the base -> target has target@s1 (source GUID, own dir)
#   but the head is (non-deterministically) "modified since" s1 -> ETXTBSY.
#   A `zfs rollback target target@s1` makes the head == the snapshot (shared
#   root block, so head-birth <= snap-creation_txg, meta-dnodes shared) and
#   should make the gate pass deterministically.
set -u
S=sudo
ALT=/tmp/x2lab-alt
W=/tmp/x2roll
rm -rf "$W"; mkdir -p "$W"
head -c 4096 /dev/urandom > "$W/a.bin"
head -c 2048 /dev/urandom > "$W/b.bin"

setup() { # $1 = source ds name
  local DS="x2lab/$1"
  $S zfs destroy -r "$DS" 2>/dev/null || true
  $S zfs create "$DS"
  $S cp "$W/a.bin" "$ALT/$DS/a.bin"
  $S zfs snapshot "$DS@s1"
  $S cp "$W/b.bin" "$ALT/$DS/b.bin"
  $S zfs unmount "$DS"
}

# --- baseline (no rollback): expect ETXTBSY ---
setup srcA
$S zfs send --replicate x2lab/srcA@s1 > "$W/baseA" 2>/dev/null
$S zfs send -i x2lab/srcA@s1 x2lab/srcA > "$W/deltaA" 2>/dev/null
$S zfs receive x2lab/dstA < "$W/baseA" 2> "$W/e1"; echo "A base rc=$?"
$S zfs receive x2lab/dstA < "$W/deltaA" 2> "$W/e2"; echo "A delta(NoRollback) rc=$?  err:[$(cat $W/e2)]"
echo "    A files: $(ls $ALT/x2lab/dstA 2>&1|tr '\n' ' ')"
$S zfs destroy -r x2lab/dstA 2>/dev/null || true

# --- rollback: expect ok ---
setup srcB
$S zfs send --replicate x2lab/srcB@s1 > "$W/baseB" 2>/dev/null
$S zfs send -i x2lab/srcB@s1 x2lab/srcB > "$W/deltaB" 2>/dev/null
$S zfs receive x2lab/dstB < "$W/baseB" 2> "$W/e1"; echo "B base rc=$?"
echo "  B pre-rollback files: $(ls $ALT/x2lab/dstB 2>&1|tr '\n' ' ')"
$S zfs rollback x2lab/dstB x2lab/dstB@s1 2> "$W/er"; echo "  B rollback rc=$?  err:[$(cat $W/er)]"
echo "  B post-rollback files: $(ls $ALT/x2lab/dstB 2>&1|tr '\n' ' ')"
$S zfs receive x2lab/dstB < "$W/deltaB" 2> "$W/e2"; echo "B delta(Rollback) rc=$?  err:[$(cat $W/e2)]"
echo "    B files: $(ls $ALT/x2lab/dstB 2>&1|tr '\n' ' ')"
AM=$(md5sum "$W/a.bin"|cut -d' ' -f1); BM=$(md5sum "$W/b.bin"|cut -d' ' -f1)
[ -f "$ALT/x2lab/dstB/a.bin" ] && echo "    B/a.md5=$(md5sum $ALT/x2lab/dstB/a.bin|cut -d' ' -f1) expect=$AM"
[ -f "$ALT/x2lab/dstB/b.bin" ] && echo "    B/b.md5=$(md5sum $ALT/x2lab/dstB/b.bin|cut -d' ' -f1) expect=$BM"

# cleanup
$S zfs destroy -r x2lab/dstB 2>/dev/null || true
$S zfs destroy -r x2lab/srcA 2>/dev/null || true
$S zfs destroy -r x2lab/srcB 2>/dev/null || true
