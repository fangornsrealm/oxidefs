#!/usr/bin/env bash
# x4tok — reproduce the X04 resume-token flow; print the exact token.
set -u
SUDO="sudo"
WORK=$(mktemp -d /tmp/x4tok.XXXXXX)
ALT="$WORK/alt"
VDEV="$WORK/vdev.img"
dd if=/dev/zero of="$VDEV" bs=1M count=64 status=none
LO=$($SUDO losetup -f --show "$VDEV")
$SUDO zpool create -o altroot="$ALT" x4lab "$LO" || exit 1

trap '$SUDO zfs unmount -a x4lab 2>/dev/null; $SUDO zfs destroy -r x4lab/src 2>/dev/null; $SUDO zfs destroy -r x4lab/dst 2>/dev/null; $SUDO zpool destroy x4lab 2>/dev/null; $SUDO losetup -d "$LO" 2>/dev/null; rm -rf "$WORK"' EXIT

head -c 1M /dev/urandom > "$WORK/data.bin"
$SUDO zfs create x4lab/src
$SUDO cp "$WORK/data.bin" "$ALT/x4lab/src/f.bin"
$SUDO zfs unmount x4lab/src
$SUDO zfs send x4lab/src > "$WORK/full" 2> "$WORK/err"
N=$(( $(wc -c < "$WORK/full") / 2 ))
head -c "$N" "$WORK/full" > "$WORK/part"
OUT=$($SUDO zfs receive -s x4lab/dst < "$WORK/part" 2> "$WORK/err")
echo "receive rc=$? out=[$OUT]"
echo "--- stderr ---"; cat "$WORK/err"
TOKEN=$($SUDO zfs get -H -o value receive_resume_token x4lab/dst 2>"$WORK/err2")
echo "token=[$TOKEN]"
echo "token hexdump (first 120 bytes):"
printf '%s' "$TOKEN" | head -c 120 | od -c | head -8
echo "--- send -t ---"
$SUDO zfs send -t "$TOKEN" > "$WORK/resume" 2> "$WORK/err3"
echo "send rc=$?"; cat "$WORK/err3"
[ -s "$WORK/resume" ] && echo "resume stream: $(wc -c < "$WORK/resume") bytes"
