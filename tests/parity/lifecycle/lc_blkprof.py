#!/usr/bin/env python3
"""lc_blkprof.py — per-block profile of a single-vdev (C- or OX-leg) image:
for every live block referenced by the MOS tree, record (offset, asize,
lsize, ndvas, comp, level), deduped by (offset, asize).

Emits:
  - histogram by (ndvas, asize)
  - metaslab x ndvas matrix (block counts)
  - DVA-copy metaslab split (DVA0=PRIMARY / DVA1=SECONDARY / DVA2=CLAIM)

Same walker blind spots as lc_alloc_list.py (applied identically to both
legs, so the comparison stays valid).

Usage: lc_blkprof.py IMAGE [IMAGE ...]
"""
import sys

import lc_mos as M

MS = 1 << 24


class Walker:
    def __init__(self, img):
        self.img = img
        self.blocks = {}   # (offset, asize) -> record
        self.copy_split = {}  # copy idx -> {ms: count} (primary/secondary/claim)

    def add(self, bp):
        if bp["embd"]:
            return
        live = [(a, o) for a, v, o, g in bp["dva"] if v == 0 and a != 0]
        if not live:
            return
        for ci, (asize, offset) in enumerate(live):
            key = (offset, asize)
            ms = offset >> 24
            cs = self.copy_split.setdefault(ci, {})
            if key not in self.blocks:
                cs[ms] = cs.get(ms, 0) + 1
            if key in self.blocks:
                continue
            self.blocks[key] = dict(
                offset=offset, asize=asize, lsize=bp["lsize"],
                psize=bp["psize"], comp=bp["comp"], level=bp["level"],
                ndvas=len(live),
            )

    def read(self, bp):
        return M.read_block(self.img, bp)

    def walk_dnode(self, dnode):
        nl = dnode[2]
        nblk = dnode[3]
        indshift = dnode[1]
        leafs = []
        if nl == 0:
            return leafs
        nchild = 1 << (indshift - M.SPA_BLKPTRSHIFT)
        arr = 1 << (14 - 9)
        for i in range(nblk):
            bp = M.decode_blkptr(dnode, 64 + i * 128)
            if not M.bp_is_valid(bp):
                continue
            if nl == 1:
                self.add(bp)
                blk = self.read(bp)
                leafs += self._array_leafs(blk, i * arr)
            else:
                self.add(bp)
                l1 = self.read(bp)
                base = i * nchild * arr
                for j in range(nchild):
                    cbp = M.decode_blkptr(l1, j * 128)
                    if not M.bp_is_valid(cbp):
                        continue
                    self.add(cbp)
                    blk = self.read(cbp)
                    leafs += self._array_leafs(blk, base + j * arr)
        return leafs

    def _array_leafs(self, blk, base_obj):
        out = []
        for s in range(1 << (14 - 9)):
            d = blk[s * 512:(s + 1) * 512]
            if M.is_live_dnode(d):
                out.append((base_obj + s, d))
        return out


def profile(path):
    img = M.Image(path)
    ub_off, txg = M.find_uberblock(img)
    ub = img.read(ub_off, 1024)
    rootbp = M.decode_blkptr(ub, 40)
    rootblk = M.read_block(img, rootbp)
    meta = rootblk[0:512]

    w = Walker(img)
    w.add(rootbp)
    objs = {}
    for oid, d in w.walk_dnode(meta):
        objs[oid] = d
    for oid in sorted(objs):
        d = objs[oid]
        for i in range(d[3]):
            bp = M.decode_blkptr(d, 64 + i * 128)
            if M.bp_is_valid(bp):
                w.add(bp)

    return txg, objs, w


def show(path):
    txg, objs, w = profile(path)
    blocks = sorted(w.blocks.values(), key=lambda b: (b["offset"], b["asize"]))
    tot = sum(b["asize"] for b in blocks)
    print(f"== {path}")
    print(f"   uber txg={txg}  live objects={len(objs)}  "
          f"blocks={len(blocks)}  total asize={tot} ({tot >> 10} KiB)")

    hist = {}
    for b in blocks:
        hist.setdefault((b["ndvas"], b["asize"]), 0)
        hist[(b["ndvas"], b["asize"])] += 1
    print("   (ndvas, asize) -> count")
    for (n, a) in sorted(hist):
        print(f"     ndvas={n} asize=0x{a:x} : {hist[(n, a)]}")

    mat = {}
    for b in blocks:
        mat.setdefault((b["offset"] >> 24, b["ndvas"]), 0)
        mat[(b["offset"] >> 24, b["ndvas"])] += 1
    mss = sorted(set(k[0] for k in mat))
    nvs = sorted(set(k[1] for k in mat))
    print("   metaslab x ndvas -> block count")
    print("     " + " " * 12 + "".join(f"{'ndvas=' + str(v):>8s} " for v in nvs))
    for ms in mss:
        row = " ".join(f"{mat.get((ms, v), 0):>7d} " for v in nvs)
        print(f"     ms{ms:<9d}{row}")

    print("   DVA-copy metaslab split (DVA0=PRIMARY DVA1=SECONDARY DVA2=CLAIM)")
    for ci in sorted(w.copy_split):
        print(f"     DVA{ci}: " + " ".join(f"ms{ms}={c}"
                                           for ms, c in sorted(w.copy_split[ci].items())))
    print()


if __name__ == "__main__":
    for p in sys.argv[1:]:
        show(p)
