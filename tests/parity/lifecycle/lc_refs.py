#!/usr/bin/env python3
"""Scan a leg image for u64 references to a set of object ids, to find
which on-disk structure references them (labels, ZAP micros, arrays).

Usage: lc_refs.py <image> <id> [<id> ...]
Prints every 8-aligned offset (block-aligned scan of likely metadata
regions) where any target id appears as a little-endian u64, grouped by
64 KiB/1 MiB context so the containing structure is guessable.
"""
import sys

def main():
    img = sys.argv[1]
    targets = {int(x, 0) for x in sys.argv[2:]}
    with open(img, "rb") as f:
        data = f.read()
    n = len(data)
    hits = {}
    for t in targets:
        needle = t.to_bytes(8, "little")
        off = 0
        while True:
            off = data.find(needle, off)
            if off < 0:
                break
            hits.setdefault(off, []).append(t)
            off += 8
    # Report all hits (an image this small has few); sorted by offset.
    for off in sorted(hits):
        # nearest 1 MiB / 4 KiB context
        mb = off >> 20
        kb = (off & 0xFFFFF) >> 12
        align8 = off % 8
        print(f"off=0x{off:x} (MiB {mb} + 4K {kb}) align8={align8} -> {hits[off]}")

if __name__ == "__main__":
    main()
