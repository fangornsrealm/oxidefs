#!/usr/bin/env python3
"""Scan a pool image for uberblock rings, label structure, and data layout.

Prints:
  - every location holding a valid uberblock (magic 0x00BAB10c, version 1)
    with txg, rootbp raw words, decoded DVA0 under the standard encoding
  - the first non-zero byte past the label region (data start heuristic)
"""
import struct, sys

UB_MAGIC = 0x00BAB10C
SIZE = 64 * 1024 * 1024


def dva_decode(w0, w1):
    asize = (w0 & 0xFFFFFF) << 9
    vdev = (w0 >> 32) & 0xFFFFFF
    offset = (w1 & ((1 << 63) - 1)) << 9
    gang = bool(w1 >> 63)
    return asize, vdev, offset, gang


def main(path):
    with open(path, "rb") as f:
        img = f.read()
    assert len(img) == SIZE, f"unexpected size {len(img)}"
    print(f"== {path} ==")
    # 1) find all valid uberblocks (256-byte window scan at 1K stride)
    print("-- uberblocks (magic+version) --")
    hits = []
    for off in range(0, SIZE, 0x400):
        b = img[off:off + 48]
        if len(b) < 48:
            break
        magic, version, txg, guid, ts = struct.unpack_from("<5Q", b)
        if magic == UB_MAGIC and version == 1:
            w0, w1 = struct.unpack_from("<QQ", img, off + 40)
            a, v, o, g = dva_decode(w0, w1)
            hits.append((off, txg, a, v, o, g))
    for off, txg, a, v, o, g in hits:
        print(f"  ub @ {off:#x} txg={txg} rootbp DVA0: asize={a:#x} vdev={v} offset={o:#x} gang={g}")
    # 2) first non-zero 4K block outside [0, 4MiB) and inside
    def first_nonzero(lo, hi):
        for blk in range(lo // 4096, hi // 4096):
            if any(img[blk * 4096:(blk + 1) * 4096]):
                return blk * 4096
        return None
    print(f"-- first non-zero 4K block in [0,4MiB): {hex(first_nonzero(0, 4 * 1024 * 1024) or 0)}")
    print(f"-- first non-zero 4K block in [4MiB,end-512K): {hex(first_nonzero(4 * 1024 * 1024, SIZE - 512 * 1024) or 0)}")
    print(f"-- first non-zero 4K block in [end-512K,end): {hex(first_nonzero(SIZE - 512 * 1024, SIZE) or 0)}")
    # 3) zero-run summary: print the span of zero 4K-blocks at the start
    zeros = 0
    blk = 0
    while blk * 4096 < SIZE and not any(img[blk * 4096:(blk + 1) * 4096]):
        zeros += 1
        blk += 1
    print(f"-- leading zero 4K blocks: {zeros} (up to {zeros * 4096:#x})")


if __name__ == "__main__":
    main(sys.argv[1])
