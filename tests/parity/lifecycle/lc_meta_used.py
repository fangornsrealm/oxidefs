#!/usr/bin/env python3
"""Confirm the meta-dnode dn_used = mos_copies * sum(stored asize of its data blocks).
Decodes the canonical target's meta-dnode L0 blkptrs and sums their asizes."""
import sys
import os
_here = os.path.dirname(os.path.abspath(__file__))
os.chdir(_here)
sys.path.insert(0, _here)
import lc_mos as M

img = M.Image(sys.argv[1] if len(sys.argv) > 1 else "results/churn_trace/img2_0.img")
ub_off, txg = M.find_uberblock(img)
rootbp = M.decode_blkptr(img.data, ub_off + 40)
rootblk = M.read_block(img, rootbp)
meta = rootblk[0:512]
nlvl = meta[2]
nblk = meta[3]
indshift = meta[1]
used = int.from_bytes(meta[24:32], "little")
print(f"meta: nlvl={nlvl} nblk={nblk} indshift={indshift} used={used:#x}")

SPA_BLKPTRSHIFT = 7
total = 0
n_live = 0
for i in range(nblk):
    l1bp = M.decode_blkptr(meta, 64 + i * 128)
    if not M.bp_is_valid(l1bp):
        print(f"  interior[{i}]: (hole)")
        continue
    a1 = l1bp["dva"][0][0]
    print(f"  interior[{i}]: lsize={l1bp['lsize']} asize={a1:#x}")
    total += a1  # the interior block is part of the dnode's data
    l1 = M.read_block(img, l1bp)
    epbs = indshift - SPA_BLKPTRSHIFT
    nchild = 1 << epbs
    for j in range(nchild):
        cbp = M.decode_blkptr(l1, j * 128)
        if M.bp_is_valid(cbp):
            a = cbp["dva"][0][0]
            print(f"    L0[{j}]: lsize={cbp['lsize']} asize={a:#x} "
                  f"comp={cbp['comp']} typ={cbp['typ']}")
            total += a
            n_live += 1
print(f"live L0 blocks: {n_live}; sum(asizes incl interior)={total:#x}")
for copies in (1, 2, 3):
    mark = "  <-- matches used" if copies * total == used else ""
    print(f"  copies={copies}: {copies*total:#x}{mark}")
