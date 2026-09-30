#!/usr/bin/env bash
# X02 A/B (K6-12): each iteration runs BOTH the baseline (no rollback) and the
# rollback protocol in the same pool state, so the contrast is direct.
set -u
S=sudo
ALT=/tmp/x2lab-alt
W=/tmp/x2ab
rm -rf "$W"; mkdir -p "$W"
head -c 4096 /dev/urandom > "$W/a.bin"
head -c 2048 /dev/urandom > "$W/b.bin"
AM=$(md5sum "$W/a.bin"|cut -d' ' -f1); BM=$(md5sum "$W/b.bin"|cut -d' ' -f1)
N=${1:-12}

bpass=0; bfail=0; rpass=0; rfail=0
for i in $(seq 1 $N); do
  SRC="x2lab/as$i"; D1="x2lab/bd$i"; D2="x2lab/rd$i"
  $S zfs destroy -r "$SRC" 2>/dev/null || true
  $S zfs destroy -r "$D1" 2>/dev/null || true
  $S zfs destroy -r "$D2" 2>/dev/null || true
  $S zfs create "$SRC" 2>/dev/null
  $S cp "$W/a.bin" "$ALT/$SRC/a.bin" 2>/dev/null
  $S zfs snapshot "$SRC@s1" 2>/dev/null
  $S cp "$W/b.bin" "$ALT/$SRC/b.bin" 2>/dev/null
  $S zfs unmount "$SRC" 2>/dev/null
  $S zfs send --replicate "$SRC@s1" > "$W/base" 2>/dev/null
  $S zfs send -i "$SRC@s1" "$SRC" > "$W/delta" 2>/dev/null

  # baseline
  $S zfs receive "$D1" < "$W/base" 2>/dev/null
  $S zfs receive "$D1" < "$W/delta" 2> "$W/e1"; r1=$?
  ok1=$([ "$r1" = 0 ] && [ "$(md5sum $ALT/$D1/b.bin 2>/dev/null|cut -d' ' -f1)" = "$BM" ] && echo PASS || echo FAIL)
  # rollback
  $S zfs receive "$D2" < "$W/base" 2>/dev/null
  $S zfs rollback "$D2@s1" 2>/dev/null
  $S zfs receive "$D2" < "$W/delta" 2> "$W/e2"; r2=$?
  ok2=$([ "$r2" = 0 ] && [ "$(md5sum $ALT/$D2/b.bin 2>/dev/null|cut -d' ' -f1)" = "$BM" ] && echo PASS || echo FAIL)
  [ "$ok1" = PASS ] && bpass=$((bpass+1)) || bfail=$((bfail+1))
  [ "$ok2" = PASS ] && rpass=$((rpass+1)) || rfail=$((rfail+1))
  echo "  [$i] baseline=$ok1 rc=$r1 | rollback=$ok2 rc=$r2   e1=[$(head -1 $W/e1)] e2=[$(head -1 $W/e2)]"
  $S zfs destroy -r "$D1" 2>/dev/null || true
  $S zfs destroy -r "$D2" 2>/dev/null || true
  $S zfs destroy -r "$SRC" 2>/dev/null || true
done
echo "=== baseline: $bpass pass / $bfail fail | rollback: $rpass pass / $rfail fail (of $N) ==="
