#!/usr/bin/env python3
"""Classify the 512-byte blocks that differ between two pool images.

Regions (64 MiB file, 256K labels):
  L0   [0x0000000, 0x400000)  label 0
  L1   [0x0400000, 0x800000)  label 1
  boot [0x0800000, 0x4000000) boot area (no pool data for single-file vdev)
  DATA [0x4000000, ...)       data: asize space, file_off = asize + 0x400000
"""
import sys

BS = 512

def regions(off):
    if off < 0x40000: return ['L0']
    if off < 0x80000: return ['L1']
    if off < 0x3F80000: return ['boot']
    if off < 0x3FC0000: return ['L2']
    if off < 0x4000000: return ['L3']
    a = off - 0x400000
    ms = a >> 24  # 16 MiB metaslab index
    return [f'DATA ms={ms} a=0x{a:x}']

def main(a_path, b_path):
    a = open(a_path, 'rb').read()
    b = open(b_path, 'rb').read()
    n = min(len(a), len(b)) // BS
    diffs = []
    for i in range(n):
        if a[i*BS:(i+1)*BS] != b[i*BS:(i+1)*BS]:
            diffs.append(i)
    print(f"{a_path} vs {b_path}: {len(diffs)} changed 512B blocks")
    for i in diffs:
        off = i * BS
        # nonzero check in both
        za = a[i*BS:(i+1)*BS].count(0) == BS
        zb = b[i*BS:(i+1)*BS].count(0) == BS
        print(f"  {off:#010x} {'zero' if za else 'nonzero'}->{'' if not zb else 'zero'} "
              f"[{', '.join(regions(off))}] "
              f"az={a[i*BS:(i+1)*BS][:8].hex()} bz={b[i*BS:(i+1)*BS][:8].hex()}")

if __name__ == '__main__':
    main(sys.argv[1], sys.argv[2])
