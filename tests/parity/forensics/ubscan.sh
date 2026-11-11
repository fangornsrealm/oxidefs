#!/bin/sh
# ubscan.sh <file> — scan label 0's uberblock ring (128K at 0x20000,
# vl_uberblock per vdev_impl.h) and print every slot whose
# magic == 0x00bab10c with its first uint64s.
f="$1"
start=131072
len=131072
slot=1024
i=0
found=0
while [ $i -lt $len ]; do
    off=$((start + i))
    magic=$(od -A n -j "$off" -N 8 -t u8 "$f" 2>/dev/null | tr -d ' \n')
    if [ -n "$magic" ] && [ "$magic" != "0" ]; then
        case "$magic" in
            12235020)  # 0x00bab10c
                vals=$(od -A n -j "$off" -N 56 -t u8 "$f" | tr -d '\n' | tr -s ' ')
                echo "slot=$((i/slot)) off=$off: $vals"
                found=1
                ;;
        esac
    fi
    i=$((i + slot))
done
if [ $found -eq 0 ]; then
    echo "no valid uberblocks found in label 0 ring"
fi
exit 0
