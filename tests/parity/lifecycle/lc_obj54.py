#!/usr/bin/env python3
"""lc_obj54.py — decode dataset bonuses (45/48/54) of the C image."""
import struct
import sys

from lc_mos import Image, find_uberblock, decode_blkptr, read_block, walk_dnode_tree

img = Image(sys.argv[1])
ub_off, _ = find_uberblock(img)
rootbp = decode_blkptr(img.read(ub_off, 1024), 40)
meta = read_block(img, rootbp)[:512]
for oid, d in walk_dnode_tree(img, meta):
    if oid in (45, 48, 54):
        bonus = d[192:192 + 320]
        v = struct.unpack_from("<16Q", bonus, 0)
        tail = struct.unpack_from("<4Q", bonus, 256)
        print(f"obj {oid}: dir={v[0]} prev={v[1]}/{v[2]} next={v[3]} "
              f"snapnames={v[4]} children={v[5]} crt={v[6]}/{v[7]} "
              f"deadlist={v[8]} ref={v[9]}/{v[10]}/{v[11]} uniq={v[12]} "
              f"flags={v[15]}")
        print(f"   next_clones={tail[0]} props={tail[1]} "
              f"userrefs={tail[2]} pad0={tail[3]}")
