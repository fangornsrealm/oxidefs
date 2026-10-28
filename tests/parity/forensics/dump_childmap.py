#!/usr/bin/env python3
"""Dump the root child map (and any micro-ZAP bonus) of a pool image.

Usage: dump_childmap.py <image> [dir-objid]

Reads the MOS dnode array, finds the given dir object (default: the root
dir, whose bonus dd_child_dir_zapobj names the child map), and decodes
the child map's micro-ZAP (entries live in the dnode after the bonus)
or its first data block (fatty ZAP), printing name -> value.
"""
import struct
import sys
import decode_mos as dm

MAGIC = 0x670e19b683c8e7f2


def u64(b, off):
    return struct.unpack_from('<Q', b, off)[0]


def decode_microzap(b, off):
    """Decode a micro-ZAP starting at b[off:]; returns dict."""
    if u64(b, off) != MAGIC:
        raise ValueError('not a microzap at offset')
    numused = u64(b, off + 8)
    numslots = u64(b, off + 16)
    p = off + 24  # level(1)+shift(1)+pad(2)+pad(2) = 6 -> 24
    out = {}
    for _ in range(numused):
        # key: 1-byte len prefix
        klen = b[p]
        p += 1
        key = b[p:p + klen]
        p += klen
        val = u64(b, p)
        p += 8
        # pad to 8
        p += (-p) % 8
        out[key.decode('utf-8', 'replace')] = val
    return out


def main(path, dir_obj=32):
    img = open(path, 'rb').read()
    r = dm.decode(img, path)
    dnodes = dict(((o, l, s), raw) for o, l, s, raw in r['dnodes'])
    by_obj = {o: (raw, l, s) for o, l, s, raw in r['dnodes']}
    if dir_obj not in by_obj:
        sys.exit(f'dir {dir_obj} not in MOS')
    raw, _, _ = by_obj[dir_obj]
    c = dm.dnode_core(raw)
    bonuslen = c['bonuslen']
    # dnode: 128-byte phys, then bonus
    base = 128
    # dir bonus: dd_child_dir_zapobj at offset 32
    zapobj = dm.u64(raw, base + bonuslen - 0)  # placeholder
    # Actually parse from bonus start:
    b = raw[base:base + bonuslen]
    zapobj = struct.unpack_from('<Q', b, 32)[0]
    print(f'dir {dir_obj}: bonus_len={bonuslen} childmap={zapobj}')
    if zapobj not in by_obj:
        sys.exit(f'childmap {zapobj} not in MOS')
    zraw, zl, zs = by_obj[zapobj]
    zc = dm.dnode_core(zraw)
    zbonus = zc['bonuslen']
    # microzap content follows the bonus within the dnode
    off = 128 + zbonus
    if u64(zraw, off) == MAGIC:
        entries = decode_microzap(zraw, off)
    else:
        # fatty: decode first block
        sys.exit(f'childmap {zapobj} is not a microzap (offset {off:#x})')
    for k in sorted(entries):
        print(f'  {k} = 0x{entries[k]:x} ({entries[k]})')


if __name__ == '__main__':
    path = sys.argv[1]
    dir_obj = int(sys.argv[2], 0) if len(sys.argv) > 2 else 32
    main(path, dir_obj)
