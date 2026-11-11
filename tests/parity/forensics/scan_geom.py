#!/usr/bin/env python3
"""Scan a pool image for uberblock rings, label structure, and data layout.

Prints:
  - every location holding a valid uberblock (magic 0x00BAB10c, version
    2/3/5000) with txg, rootbp raw words, decoded DVA0 under the standard
    encoding
  - the first non-zero byte past the label region (data start heuristic)

Works on any image size (64 MiB baseline pools and 128 MiB lifecycle cells).
"""
import struct, sys

UB_MAGIC = 0x00BAB10C
UB_VERSIONS = (2, 3, 5000)   # UB_V1, UB_V2, UB_V3 (sys/uberblock.h)
DATA_START = 4 * 1024 * 1024     # VDEV_LABEL_START_SIZE
END_SIZE = 512 * 1024           # VDEV_LABEL_END_SIZE


def dva_decode(w0, w1):
    asize = (w0 & 0xFFFFFF) << 9
    vdev = (w0 >> 32) & 0xFFFFFF
    offset = (w1 & ((1 << 63) - 1)) << 9
    gang = bool(w1 >> 63)
    return asize, vdev, offset, gang


def main(path):
    with open(path, "rb") as f:
        img = f.read()
    size = len(img)
    print(f"== {path} (size={size:#x}) ==")
    # 1) find all valid uberblocks (1K-stride scan of the whole image)
    print("-- uberblocks (magic + known version) --")
    hits = []
    for off in range(0, size - 48, 0x400):
        b = img[off:off + 48]
        magic, version, txg, guid, ts = struct.unpack_from("<5Q", b)
        if magic == UB_MAGIC and version in UB_VERSIONS:
            w0, w1 = struct.unpack_from("<QQ", img, off + 40)
            a, v, o, g = dva_decode(w0, w1)
            hits.append((off, txg, a, v, o, g))
    for off, txg, a, v, o, g in hits:
        print(f"  ub @ {off:#x} txg={txg} rootbp DVA0: asize={a:#x} vdev={v} offset={o:#x} gang={g}")
    # 2) first non-zero 4K block in each region
    def first_nonzero(lo, hi):
        for blk in range(lo // 4096, hi // 4096):
            if any(img[blk * 4096:(blk + 1) * 4096]):
                return blk * 4096
        return None
    print(f"-- first non-zero 4K block in [0,{DATA_START:#x}): {hex(first_nonzero(0, DATA_START) or 0)}")
    print(f"-- first non-zero 4K block in [{DATA_START:#x},{size - END_SIZE:#x}): {hex(first_nonzero(DATA_START, size - END_SIZE) or 0)}")
    print(f"-- first non-zero 4K block in [{size - END_SIZE:#x},{size:#x}): {hex(first_nonzero(size - END_SIZE, size) or 0)}")
    # 3) zero-run summary: print the span of zero 4K-blocks at the start
    zeros = 0
    blk = 0
    while blk * 4096 < size and not any(img[blk * 4096:(blk + 1) * 4096]):
        zeros += 1
        blk += 1
    print(f"-- leading zero 4K blocks: {zeros} (up to {zeros * 4096:#x})")


if __name__ == "__main__":
    main(sys.argv[1])
