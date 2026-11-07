#!/usr/bin/env python3
"""lc_deadlist.py — decode DEADLIST objects (type=50) from a raw vdev image.
Usage: lc_deadlist.py IMAGE [OBJID ...]  (defaults: all type=50 objects)
"""
import struct
import sys

import lc_mos as M

img = M.Image(sys.argv[1])
ub_off, txg = M.find_uberblock(img)
rootbp = M.decode_blkptr(img.read(ub_off, 1024), 40)
rootblk = M.read_block(img, rootbp)
meta = rootblk[0:512]
objs = dict(M.walk_dnode_tree(img, meta))

want = set(int(x) for x in sys.argv[2:]) or None
for o in sorted(objs):
    d = objs[o]
    if d[0] != 50:
        continue
    if want and o not in want:
        continue
    nb = d[3]
    print(f"obj={o} DEADLIST nblk={nb} "
          f"used={struct.unpack_from('<Q', d, 24)[0]:#x}")
    if nb == 0:
        print("  (empty)")
        continue
    bp = M.decode_blkptr(d, 64)
    data = M.read_block(img, bp)
    n = len(data) // 8
    dead = [struct.unpack_from("<Q", data, i * 8)[0] for i in range(n)]
    print(f"  count={n} dead objects: {dead}")
