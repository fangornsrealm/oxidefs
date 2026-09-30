#!/usr/bin/env bash
# X02 protocol probe (K6-12): the CLONE-OF-SOURCE protocol.
#   clone src@s1 -> src_clone (head == s1 state, ds_prev = src@s1 [real GUID],
#   CoW-shared blocks => identical meta-dnodes => NOT "modified since" s1).
#   Then write b.bin to the ORIGIN, send the s1->head delta, receive it onto
#   the CLONE. Both C gates should pass deterministically:
#     (1) fromguid match: clone's ds_prev = src@s1 (source GUID)
#     (2) not modified:   head shares s1's blocks (meta-dnodes identical)
set -u
S=sudo
ALT=/tmp/x2lab-alt
W=/tmp/x2clone
rm -rf "$W"; mkdir -p "$W"
head -c 4096 /dev/urandom > "$W/a.bin"
head -c 2048 /dev/urandom > "$W/b.bin"

$S zfs destroy -r x2lab/src 2>/dev/null || true
$S zfs destroy -r x2lab/src_clone 2>/dev/null || true
$S zfs create x2lab/src
$S cp "$W/a.bin" "$ALT/x2lab/src/a.bin"; echo "write a.bin rc=$?"
$S zfs snapshot x2lab/src@s1
# clone the SOURCE's snapshot (NOT a received one)
$S zfs clone x2lab/src@s1 x2lab/src_clone; echo "clone rc=$?"
echo "  clone files: $(ls $ALT/x2lab/src_clone 2>&1 | tr '\n' ' ')"
# write b.bin to the ORIGIN (after s1)
$S cp "$W/b.bin" "$ALT/x2lab/src/b.bin"; echo "write b.bin rc=$?"
$S zfs unmount x2lab/src
$S zfs send -i x2lab/src@s1 x2lab/src > "$W/delta.stream" 2> "$W/delta.err"
echo "delta send rc=$? bytes=$(wc -c < $W/delta.stream) err:[$(cat $W/delta.err)]"

echo
echo "=== receive the delta onto the clone (expect ok) ==="
$S zfs receive x2lab/src_clone < "$W/delta.stream" 2> "$W/recv.err"
rc=$?
echo "delta recv onto clone rc=$?  err:[$(cat $W/recv.err)]"
echo "  clone files after: $(ls $ALT/x2lab/src_clone 2>&1 | tr '\n' ' ')"
AM=$(md5sum "$W/a.bin" | cut -d' ' -f1); BM=$(md5sum "$W/b.bin" | cut -d' ' -f1)
[ -f "$ALT/x2lab/src_clone/a.bin" ] && echo "  clone/a.md5=$(md5sum $ALT/x2lab/src_clone/a.bin|cut -d' ' -f1) expect=$AM"
[ -f "$ALT/x2lab/src_clone/b.bin" ] && echo "  clone/b.md5=$(md5sum $ALT/x2lab/src_clone/b.bin|cut -d' ' -f1) expect=$BM"
$S zfs list -o name,type,origin x2lab/src_clone 2>&1

# cleanup
$S zfs destroy -r x2lab/src_clone 2>/dev/null || true
$S zfs destroy -r x2lab/src 2>/dev/null || true
