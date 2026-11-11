#!/usr/bin/env python3
"""oxinv.py — tolerant OX-pool MOS inventory. Walks the meta-dnode tree,
skips (and reports) any block that fails to read, and lists every live
dnode's type + bonuslen. Focus: type-8 space-map bonuslen (320 vs 24),
type-2 OBJ_ARR metaslab arrays.
"""
import sys
import struct

import os
sys.path.insert(0, os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "lifecycle")))
import lc_mos as M  # noqa: E402
from decode_mos import lz4_decompress as py_lz4  # noqa: E402

POOL = sys.argv[1] if len(sys.argv) > 1 else \
    "tests/parity/lifecycle/results/work/lc_mirror_ox"

# vdev 0 -> leg_0 (top A), vdev 1 -> leg_add_0 (top B)
legs = [
    M.Image(f"{POOL}/leg_0.img"),
    M.Image(f"{POOL}/leg_add_0.img"),
]


class MI:
    def __init__(self, legs):
        self.legs = legs

    @property
    def data(self):
        return self.legs[0].data

    def read(self, off, n):
        return self.legs[0].read(off, n)


BAD = []


def rblock(img, bp):
    asize, vdev, offset, gang = bp["dva"][0]
    if vdev >= len(img.legs):
        BAD.append(f"vdev {vdev} out of range (off={offset:#x})")
        return None
    iv = img.legs[vdev]
    phys = offset + M.LABEL_START
    raw = iv.read(phys, max(asize, M.BLOCK))
    if asize == bp["lsize"]:
        return raw[:bp["lsize"]]
    if bp["comp"] == M.ZFS_COMPRESS_LZ4:
        bufsiz = struct.unpack_from(">I", raw, 0)[0]
        if bufsiz + 4 > len(raw) or bufsiz > 1 << 24:
            BAD.append(f"LZ4 bufsiz={bufsiz:#x} asize={asize:#x} "
                       f"vdev={vdev} off={offset:#x}")
            return None
        try:
            return py_lz4(raw[4:4 + bufsiz], bp["lsize"])
        except Exception as e:
            BAD.append(f"LZ4 fail vdev={vdev} off={offset:#x}: {e}")
            return None
    return raw[:bp["lsize"]]


img = MI(legs)
ub_off, txg = M.find_uberblock(img)
ub = img.read(ub_off, 1024)
rootbp = M.decode_blkptr(ub, 40)
print(f"== {POOL} uber txg={txg}")
print("== ub rootbp ==")
for i, (a, v, o, g) in enumerate(rootbp["dva"]):
    print(f"  dva[{i}]: asize={a:#x} vdev={v} off={o:#x} gang={g}")
print(f"  comp={rootbp['comp']} lsize={rootbp['lsize']} "
      f"type={rootbp['typ']} level={rootbp['level']}")

rootblk = rblock(img, rootbp)
if rootblk is None:
    print("!! root block unreadable; aborting")
    sys.exit(1)
meta = rootblk[0:512]
print(f"meta dnode: type={meta[0]} indshift={meta[1]} nlvl={meta[2]} "
      f"nblk={meta[3]} bonuslen={struct.unpack_from('<H', meta, 10)[0]}")

nlvl = meta[2]
nblk = meta[3]
indshift = meta[1]

objs = {}
if nlvl == 1:
    for i in range(nblk):
        cbp = M.decode_blkptr(meta, 64 + i * 128)
        if not M.bp_is_valid(cbp):
            continue
        cblk = rblock(img, cbp)
        if cblk is None:
            continue
        for s in range(32):
            d = cblk[s * 512:(s + 1) * 512]
            if M.is_live_dnode(d):
                objs[i * 32 + s] = d
elif nlvl == 2:
    epbs = indshift - M.SPA_BLKPTRSHIFT
    nchild = 1 << epbs
    for i in range(nblk):
        l1bp = M.decode_blkptr(meta, 64 + i * 128)
        if not M.bp_is_valid(l1bp):
            continue
        l1 = rblock(img, l1bp)
        if l1 is None:
            continue
        base = i * nchild * 32
        for j in range(nchild):
            cbp = M.decode_blkptr(l1, j * 128)
            if not M.bp_is_valid(cbp):
                continue
            cblk = rblock(img, cbp)
            if cblk is None:
                continue
            for s in range(32):
                d = cblk[s * 512:(s + 1) * 512]
                if M.is_live_dnode(d):
                    objs[base + j * 32 + s] = d
else:
    print("!! nlvl not handled")

print(f"\n== live objects: {len(objs)}  (bad blocks skipped: {len(BAD)}) ==")
for b in BAD:
    print(f"   BAD: {b}")

print("\n== space maps (type=8) ==")
for o in sorted(o for o, d in objs.items() if d[0] == 8):
    d = objs[o]
    blen = struct.unpack_from("<H", d, 10)[0]
    used = struct.unpack_from("<Q", d, 24)[0]
    # bonus @ 64 + nblk*128
    nblk = d[3]
    bonus = d[64 + nblk * 128:64 + nblk * 128 + min(blen, 320)]
    if blen >= 24:
        smp_len = struct.unpack_from("<Q", bonus, 8)[0]
        smp_alloc = struct.unpack_from("<q", bonus, 16)[0]
    else:
        smp_len = smp_alloc = -1
    print(f"  obj={o:4d} nblk={nblk} bonuslen={blen:4d} used={used:#x} "
          f"smp_length={smp_len:#x} smp_alloc={smp_alloc:#x}")

print("\n== OBJ_ARR (type=2) metaslab-array candidates ==")
for o in sorted(o for o, d in objs.items() if d[0] == 2):
    d = objs[o]
    nblk = d[3]
    print(f"  obj={o:4d} nblk={nblk} bonuslen={struct.unpack_from('<H',d,10)[0]}")

print("\n== full inventory (type,count) ==")
from collections import Counter
cnt = Counter(d[0] for d in objs.values())
for t in sorted(cnt):
    print(f"  type={t:3d} ({M.dmu_ot_name(t)}): {cnt[t]}")
