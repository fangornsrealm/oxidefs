#!/usr/bin/env python3
"""badblk.py — inspect the OX bad block (vdev 1, off 0xa00) and its blkptr.
Walks L1[0], prints child blkptrs, hexdumps the block on top B and the
same DVA offset on top A, and compares the two mirror legs of top B.
"""
import sys
import struct

sys.path.insert(0, "tests/parity/lifecycle")
sys.path.insert(0, "tests/parity/forensics")
import lc_mos as M  # noqa: E402
from decode_mos import lz4_decompress as py_lz4  # noqa: E402

P = "tests/parity/lifecycle/results/work/lc_mirror_ox"
legA = M.Image(f"{P}/leg_0.img")
legA2 = M.Image(f"{P}/leg_1.img")
legB = M.Image(f"{P}/leg_add_0.img")
legB2 = M.Image(f"{P}/leg_add_1.img")

L = M.LABEL_START  # 0x400000


def rd(img, off, n):
    return img.read(off, n)


ub_off, txg = M.find_uberblock(legA)
ub = legA.read(ub_off, 1024)
rootbp = M.decode_blkptr(ub, 40)
print("ub rootbp dvad:", [(v, o) for (_, v, o, _) in rootbp["dva"]])
# root block is on vdev 0 (top A) per dva[0]
r = rootbp["dva"][0]
rootblk = py_lz4(legA.read(L + r[2], max(r[0], 4096))[4:4 + struct.unpack_from('>I', legA.read(L + r[2], 8), 0)[0]], 4096)
meta = rootblk[0:512]
nlvl, nblk, indshift = meta[2], meta[3], meta[1]
epbs = indshift - M.SPA_BLKPTRSHIFT
nchild = 1 << epbs
print(f"meta nlvl={nlvl} nblk={nblk} indshift={indshift} nchild={nchild}")

# L1[0]
l1bp = M.decode_blkptr(meta, 64)
a1, v1, o1, g1 = l1bp["dva"][0]
print(f"L1[0]: vdev={v1} off={o1:#x} asize={a1:#x} comp={l1bp['comp']} "
      f"lsize={l1bp['lsize']} type={l1bp['typ']}")
legL1 = legA if v1 == 0 else legB
raw1 = legL1.read(L + o1, max(a1, 4096))
l1 = py_lz4(raw1[4:4 + struct.unpack_from('>I', raw1, 0)[0]], l1bp["lsize"])

print("\n== L1[0] child blkptrs 0..10 ==")
for j in range(11):
    cbp = M.decode_blkptr(l1, j * 128)
    a, v, o, g = cbp["dva"][0]
    if a == 0:
        print(f"  A[0][{j}]: (hole)")
        continue
    print(f"  A[0][{j}]: vdev={v} off={o:#x} asize={a:#x} comp={cbp['comp']} "
          f"({M.COMP_NAMES.get(cbp['comp'])}) lsize={cbp['lsize']} "
          f"type={cbp['typ']}({M.dmu_ot_name(cbp['typ'])})")

# The bad block: vdev=1 off=0xa00
off_bad = 0xa00
print("\n== hexdump at top-B 0x400a00 (leg_add_0) ==")
print(legB.read(L + off_bad, 64).hex())
print("== hexdump at top-B 0x400a00 (leg_add_1) ==")
print(legB2.read(L + off_bad, 64).hex())
print("== hexdump at top-A 0x400a00 (leg_0) ==")
print(legA.read(L + off_bad, 64).hex())
print("== mirror legs identical? ==", legB.read(L + off_bad, 64) == legB2.read(L + off_bad, 64))
