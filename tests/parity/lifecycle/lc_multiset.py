#!/usr/bin/env python3
"""lc_multiset.py — multiset (bag) comparison of non-zero, non-label 4 KiB
blocks between two vdev images.

Purpose: separate PLACEMENT differences (same set of on-disk objects,
written at different offsets) from CONTENT differences (oxide actually
wrote a different object than C wrote).

Usage:
  lc_multiset.py A.img B.img [--block 4096] [--labels 4194304,524288]

Output:
  counts of shared / a-only / b-only distinct block contents,
  and (if few) the first 8-byte words of a-only / b-only blocks with
  offsets, so the analyst can decode them.
"""

import argparse
import hashlib
import sys
from collections import Counter

BLOCK = 4096
LABEL_START = 4 * 1024 * 1024
LABEL_END = 512 * 1024


def read_blocks(path):
    """Yield (offset, bytes) for non-zero blocks outside the label regions."""
    size = __import__("os").path.getsize(path)
    with open(path, "rb") as f:
        off = 0
        while True:
            chunk = f.read(1 << 20)
            if not chunk:
                break
            for i in range(len(chunk) // BLOCK):
                blk = chunk[i * BLOCK:(i + 1) * BLOCK]
                o = off + i * BLOCK
                if o < LABEL_START or o >= size - LABEL_END:
                    continue
                if blk != b"\x00" * BLOCK:
                    yield o, blk
            off += len(chunk)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("a")
    p.add_argument("b")
    args = p.parse_args()

    ca = Counter()
    off_a = {}
    for o, blk in read_blocks(args.a):
        h = hashlib.md5(blk).digest()
        ca[h] += 1
        off_a.setdefault(h, []).append(o)

    cb = Counter()
    off_b = {}
    for o, blk in read_blocks(args.b):
        h = hashlib.md5(blk).digest()
        cb[h] += 1
        off_b.setdefault(h, []).append(o)

    shared = sum((ca & cb).values())
    a_only = sum((ca - cb).values())
    b_only = sum((cb - ca).values())

    print(f"shared (same content, possibly different offset) = {shared} blocks")
    print(f"A-only contents (A wrote, B did not)              = {a_only} blocks")
    print(f"B-only contents (B wrote, A did not)              = {b_only} blocks")
    print(f"A total non-zero non-label = {sum(ca.values())}")
    print(f"B total non-zero non-label = {sum(cb.values())}")

    def dump(name, counter, offs, other):
        keys = sorted(counter.elements(), key=lambda h: min(offs.get(h, [1 << 62])))
        print(f"\n=== {name} ({len(keys)} blocks) ===")
        for h in keys[:48]:
            o = min(offs.get(h, []))
            # read first 64 bytes for decoding
            with open(args.a if name.startswith("A") else args.b, "rb") as f:
                f.seek(o)
                head = f.read(64)
            hexs = head.hex()
            ascii_ = "".join(chr(c) if 32 <= c < 127 else "." for c in head)
            # where does the same content live in the other image, if anywhere?
            o2 = offs.get(h)
            print(f"  off=0x{o:x} other_offs={o2 if o2 else '-'}")
            print(f"    head: {hexs[:64]}")
            print(f"    ascii: {ascii_[:32]}")
        if len(keys) > 48:
            print(f"  ... {len(keys) - 48} more")

    a_only_c = ca - cb
    b_only_c = cb - ca
    if a_only_c:
        dump("A-only", a_only_c, off_a, off_b)
    if b_only_c:
        dump("B-only", b_only_c, off_b, off_a)


if __name__ == "__main__":
    main()
