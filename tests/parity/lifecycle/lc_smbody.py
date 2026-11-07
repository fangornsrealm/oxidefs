#!/usr/bin/env python3
"""lc_smbody.py — hex dump the raw u64 words of a space-map body (or any object).
Usage: lc_smbody.py IMAGE OBJID [NWORDS]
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

oid = int(sys.argv[2])
d = objs[oid]
nb = d[3]
print(f"obj={oid} nblk={nb} indshift={d[1]} "
      f"used={struct.unpack_from('<Q', d, 24)[0]:#x} "
      f"datablkszsec={struct.unpack_from('<H', d, 8)[0]} "
      f"bonuslen={struct.unpack_from('<H', d, 10)[0]}")
bp = M.decode_blkptr(d, 64)
print(f"blkptr: lsize={bp['lsize']} psize={bp['psize']} comp={bp['comp']} "
      f"phys={bp['dva'][0][2] + M.LABEL_START:#x}")
data = M.read_block(img, bp)
nwords = len(data) // 8
nw = int(sys.argv[3]) if len(sys.argv) > 3 else min(96, nwords)
for i in range(nw):
    w = struct.unpack_from("<Q", data, i * 8)[0]
    pref = (w >> 62) & 3
    tag = {0: "E ", 2: "DBG", 3: "2W"}[pref] if pref in (0, 2, 3) else "?? "
    print(f"  w[{i:6d}] {w:016x}  {tag}")
# also print last 8 words
print("  ... last words:")
for i in range(max(0, nwords - 8), nwords):
    w = struct.unpack_from("<Q", data, i * 8)[0]
    print(f"  w[{i:6d}] {w:016x}")
# summary: zero/nonzero word map
total_zero = 0
first_zero = None
for i in range(nwords):
    w = struct.unpack_from("<Q", data, i * 8)[0]
    if w == 0:
        if first_zero is None:
            first_zero = i
        total_zero += 1
print(f"zero words total={total_zero} first_zero_at={first_zero}")
nz = [i for i in range(nwords)
      if struct.unpack_from("<Q", data, i * 8)[0] != 0]
print(f"nonzero word count={len(nz)}")
print(f"nonzero word indices: {nz}")
