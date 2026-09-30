#!/usr/bin/env bash
# x4bis — bisect the oxide receive ENOSPC threshold.
set -u
ROOT=/home/alexander/zfs/oxidefs
OFS=$ROOT/target/debug/ofs
OPOOL=$ROOT/target/debug/opool
export OFS_ROOT=$(mktemp -d /tmp/x4bis.XXXXXX)
W=$(mktemp -d /tmp/x4bisw.XXXXXX)
trap 'rm -rf "$OFS_ROOT" "$W"' EXIT
"$OPOOL" create p --size 64M || exit 1

try() { # <label> <bytes-per-file> <num-files>
    local label=$1 bs=$2 n=$3
    for i in $(seq 1 $n); do head -c "$bs" /dev/urandom > "$W/f$i.bin"; done
    "$OFS" create p/s || return 1
    "$OFS" fs format p/s --size 64M
    for i in $(seq 1 $n); do
        "$OFS" fs create p/s "f$i.bin" >/dev/null
        "$OFS" fs write p/s "f$i.bin" --file "$W/f$i.bin" >/dev/null
    done
    "$OFS" send p/s -o "$W/stream"
    "$OFS" receive --target p/d -i "$W/stream" 2> "$W/err"
    local rc=$?
    if [ $rc -eq 0 ]; then
        echo "PASS  $label  (rc=0)"
    else
        echo "FAIL  $label  ($(head -1 "$W/err"))"
    fi
    "$OFS" destroy p/d 2>/dev/null
    "$OFS" destroy p/s 2>/dev/null
}

try "4M x1" 4M 1
try "6M x1" 6M 1
try "7M x1" 7M 1
try "8M x1" 8M 1
try "4M x2 (8M total)" 4M 2
try "2M x4 (8M total)" 2M 4
