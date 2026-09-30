#!/usr/bin/env bash
# X02 protocol probe (K6-12): find the incremental send/receive protocol that
# satisfies the C ETXTBSY gate (dsl_dataset_modified_since_snap) with DATA
# present. Dimensions: delta framing (s1->head vs s1->s2). NOTE: --replicate
# on a delta REQUIRES a snapshot target (s1->s2 ok; s1->head is refused:
# "Unsupported flag with filesystem or bookmark").
set -u
S=sudo
ALT=/tmp/x2lab-alt
W=/tmp/x2lab-work
rm -rf "$W"; mkdir -p "$W"

# fresh source
$S zfs destroy -r x2lab/src 2>/dev/null || true
head -c 4096 /dev/urandom > "$W/a.bin"
head -c 2048 /dev/urandom > "$W/b.bin"
$S zfs create x2lab/src
$S cp "$W/a.bin" "$ALT/x2lab/src/a.bin";  echo "write a.bin rc=$?"
$S zfs snapshot x2lab/src@s1
$S cp "$W/b.bin" "$ALT/x2lab/src/b.bin";  echo "write b.bin rc=$?"
$S zfs snapshot x2lab/src@s2
$S zfs unmount x2lab/src
echo "src files: $(ls $ALT/x2lab/src 2>&1 | tr '\n' ' ')"

# base stream — replicate of s1 (same for every variant)
$S zfs send --replicate x2lab/src@s1 > "$W/base.stream" 2> "$W/base.err"
echo "BASE  replicate s1      rc=$?  err:[$(cat $W/base.err)]  bytes=$(wc -c < $W/base.stream)"

# delta framings (both valid in C: target is a snapshot or the head; --replicate
# is only allowed with a snapshot target, so head-delta is always non-replicate)
$S zfs send -i x2lab/src@s1 x2lab/src   > "$W/dH.stream" 2> "$W/dH.err"
echo "DELTA -i s1->head       rc=$?  err:[$(cat $W/dH.err)]  bytes=$(wc -c < $W/dH.stream)"
$S zfs send -i x2lab/src@s1 x2lab/src@s2   > "$W/dS_nr.stream"  2> "$W/dS_nr.err"
echo "DELTA -i s1->s2         rc=$?  err:[$(cat $W/dS_nr.err)]  bytes=$(wc -c < $W/dS_nr.stream)"
$S zfs send --replicate -i x2lab/src@s1 x2lab/src@s2 > "$W/dS_rep.stream" 2> "$W/dS_rep.err"
echo "DELTA --replicate s1->s2 rc=$? err:[$(cat $W/dS_rep.err)] bytes=$(wc -c < $W/dS_rep.stream)"

try() {
  local name; name="$1"
  local dstream; dstream="$2"
  local T; T="x2lab/$name"
  $S zfs destroy -r "$T" 2>/dev/null || true
  $S zfs receive "$T" < "$W/base.stream" 2> "$W/r1.err"; local rc0=$?
  $S zfs receive "$T" < "$dstream" 2> "$W/r2.err";  local rc1=$?
  local files; files=$(ls "$ALT/$T" 2>/dev/null | tr '\n' ' ')
  echo "### $name  base-rc=$rc0  delta-rc=$rc1  files=[$files]"
  echo "    base-err :[$(cat $W/r1.err)]"
  echo "    delta-err:[$(cat $W/r2.err)]"
  $S zfs destroy -r "$T" 2>/dev/null || true
}

echo
echo "=================== VARIATIONS (data present) ==================="
try v_dhead   "$W/dH.stream"
try v_ds2_nr  "$W/dS_nr.stream"
try v_ds2_rep "$W/dS_rep.stream"

# cleanup source
$S zfs destroy -r x2lab/src 2>/dev/null || true
