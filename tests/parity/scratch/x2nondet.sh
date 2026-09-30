#!/usr/bin/env bash
# X02 non-determinism + rollback verification (K6-12).
#   Run the replicate-receive -> delta protocol N times (fresh names) and
#   count PASS/FAIL, with and without a `zfs rollback` of the target to its
#   received base snapshot. The rollback should make the "modified since"
#   gate deterministic (head == snapshot => shared root block).
set -u
S=sudo
ALT=/tmp/x2lab-alt
W=/tmp/x2nd
rm -rf "$W"; mkdir -p "$W"
head -c 4096 /dev/urandom > "$W/a.bin"
head -c 2048 /dev/urandom > "$W/b.bin"
N=${1:-6}

run_one() { # $1 = with_rollback (0/1)
  local ROLL="$1" i=$RANDOM
  local SRC="x2lab/s$i" DST="x2lab/d$i"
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
  if [ "$ROLL" = 1 ]; then
    $S zfs rollback "$DST@s1" 2>/dev/null
  fi
  $S zfs receive "$DST" < "$W/delta" 2> "$W/err"
  local rc=$?
  local files; files=$(ls "$ALT/$DST" 2>/dev/null | tr '\n' ' ')
  local verdict=FAIL
  if [ "$rc" = 0 ] && [ "${files#b.bin}" != "$files" ] && [ "${files#a.bin}" != "$files" ]; then
    verdict=PASS
  fi
  echo "  [$verdict] rc=$rc files=[$files] err=[$(head -1 $W/err)]"
  $S zfs destroy -r "$DST" 2>/dev/null || true
  $S zfs destroy -r "$SRC" 2>/dev/null || true
}

echo "=== BASELINE (no rollback) x $N ==="
for i in $(seq 1 $N); do run_one 0; done

echo
echo "=== WITH ROLLBACK x $N ==="
for i in $(seq 1 $N); do run_one 1; done
