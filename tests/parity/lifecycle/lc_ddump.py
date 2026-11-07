#!/usr/bin/env python3
"""lc_ddump.py — raw hex dump of specific MOS dnodes (verify lc_mos decode)."""
import sys
from lc_mos import (Image, find_uberblock, decode_blkptr, read_block,
                    walk_dnode_tree, dmu_ot_name, LABEL_START)

img = Image(sys.argv[1])
ub_off, best_txg = find_uberblock(img)
rootbp = decode_blkptr(img.read(ub_off, 1024), 40)
rootblk = read_block(img, rootbp)
meta = rootblk[0:512]
objs = dict(walk_dnode_tree(img, meta))
print(f"txg={best_txg} live objects: {len(objs)}")
for oid in sorted(objs):
    if int(sys.argv[2]) <= oid <= int(sys.argv[3]):
        d = objs[oid]
        print(f"\nobj={oid} type={d[0]}({dmu_ot_name(d[0])}) "
              f"datablkszshift={d[1]} nlvl={d[2]} nblk={d[3]} "
              f"bt={d[4]} ck={d[5]} comp={d[6]} flags={d[7]}")
        print(f"  core64: {d[:64].hex()}")
        import struct
        blen = struct.unpack_from("<H", d, 10)[0]
        dbsec = struct.unpack_from("<H", d, 8)[0]
        maxid = struct.unpack_from("<Q", d, 16)[0]
        used = struct.unpack_from("<Q", d, 24)[0]
        print(f"  datablkszsec={dbsec} bonuslen={blen} maxblkid={maxid} "
              f"used={used:#x}")
        for i in range(3):
            bp = decode_blkptr(d, 64 + i * 128)
            if bp["dva"][0][0] != 0:
                print(f"  bp[{i}]: lsize={bp['lsize']} psize={bp['psize']} "
                      f"comp={bp['comp']} type={bp['typ']} "
                      f"phys={bp['dva'][0][2]+LABEL_START:#x} "
                      f"birth={bp['birth']} fill={bp['fill']}")
            else:
                print(f"  bp[{i}]: hole")
        if blen:
            # bonus comes after the direct blkptrs
            bonus_off = 64 + d[3] * 128
            b = d[bonus_off:bonus_off + blen]
            print(f"  bonus@{bonus_off} len={blen}: {b[:64].hex()}")
            print(f"    cont: {b[64:min(128, blen)].hex()}")
