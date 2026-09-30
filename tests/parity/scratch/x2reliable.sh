#!/usr/bin/env bash
# X02 rollback reliability (K6-12). Strict verdict: rc==0 AND both files present
# AND b.bin md5 matches. Run N times.
set -u
S=sudo
ALT=/tmp/x2lab-alt
W=/tmp/x2rel
rm -rf "$W"; mkdir -p "$W"
head -c 4096 /dev/urandom > "$W/a.bin"
head -c 2048 /dev/urandom > "$W/b.bin"
AM=$(md5sum "$W/a.bin"|cut -d' ' -f1); BM=$(md5sum "$W/b.bin"|cut -d' ' -f1)
N=${1:-12}

pass=0; failn=0
for i in $(seq 1 $N); do
  SRC="x2lab/rs$i"; DST="x2lab/rd$i"
  $S zfs destroy -r "$SRC" 2>/dev/null || true
  $S zfs destroy -r "$DST" 2>/dev/null || true
  $S zfs create "$SRC" 2>/dev/null
  $S cp "$W/a.bin" "$ALT/$SRC/a.bin" 2>/dev/null
  $S zfs snapshot "$SRC@s1" 2>/dev/null
  $S cp "$W/b.bin" "$ALT/$SRC/b.bin" 2>/dev/null
  $S zfs unmount "$SRC" 2>/dev/null
  $S zfs send --replicate "$SRC@s1" > "$W/base" 2>/dev/null
  $S zfs send -i "$SRC@s1" "$SRC" > "$W/delta" 2>/dev/null
  $S zfs receive "$DST" < "$W/base" 2>/dev/null
  $S zfs rollback "$DST@s1" 2>/dev/null
  $S zfs receive "$DST" < "$W/delta" 2> "$W/err"
  rc=$?
  ab=$([ -f "$ALT/$DST/a.bin" ] && md5sum "$ALT/$DST/a.bin" | cut -d' ' -f1)
  bb=$([ -f "$ALT/$DST/b.bin" ] && md5sum "$ALT/$DST/b.bin" | cut -d' ' -f1)
  if [ "$rc" = 0 ] && [ "$ab" = "$AM" ] && [ "$bb" = "$BM" ]; then
    pass=$((pass+1)); echo "  [$i PASS]"
  else
    failn=$((failn+1)); echo "  [$i FAIL] rc=$rc a=$([ "$ab" = "$AM" ] && echo ok || echo BAD) b=$([ "$bb" = "$BM" ] && echo ok || echo BAD) err=[$(head -1 $W/err)]"
  fi
  $S zfs destroy -r "$DST" 2>/dev/null || true
  $S zfs destroy -r "$SRC" 2>/dev/null || true
done
echo "=== ROLLBACK: $pass pass / $failn fail (of $N) ==="
