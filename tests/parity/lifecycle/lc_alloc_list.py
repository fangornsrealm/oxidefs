#!/usr/bin/env python3
"""lc_alloc_list.py — the definitive FINAL allocated (offset,size) set for a
single-vdev C-leg (Klaras) image: the union of every live vdev-0 region
referenced by the MOS tree (root block + every intermediate dnode-array /
indirect block + every object data block). Grouped by 16 MiB metaslab.

This is the true placement parity target for step-01 (create): which vdev
offsets a create actually occupies, and which metaslabs (ms0..ms6) they
span. Each triplicated copy is listed (each occupies real vdev space).

Usage: lc_alloc_list.py IMAGE
"""
import sys

import lc_mos as M

MS = 1 << 24  # metaslab size 16 MiB (ms_shift=24)


class Walker:
    def __init__(self, img):
        self.img = img
        self.regions = []
        self.seen = set()

    def add(self, bp):
        for asize, vdev, offset, gang in bp["dva"]:
            if vdev != 0 or asize == 0 or bp["embd"]:
                continue
            size = bp["lsize"]
            key = (offset, size)
            if key in self.seen:
                continue
            self.seen.add(key)
            self.regions.append(key)

    def read(self, bp):
        return M.read_block(self.img, bp)

    def walk_dnode(self, dnode):
        """Add every block in a meta-dnode tree; return leaf dnodes."""
        nl = dnode[2]
        nblk = dnode[3]
        indshift = dnode[1]
        leafs = []
        if nl == 0:
            return leafs
        nchild = 1 << (indshift - M.SPA_BLKPTRSHIFT)  # level-0 array blocks per parent
        arr = 1 << (14 - 9)  # 32 dnodes per array block
        for i in range(nblk):
            bp = M.decode_blkptr(dnode, 64 + i * 128)
            if not M.bp_is_valid(bp):
                continue
            if nl == 1:
                self.add(bp)
                blk = self.read(bp)
                leafs += self._array_leafs(blk, i * arr)
            else:  # nl == 2: this bp is a level-1 indirect block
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


def main():
    img = M.Image(sys.argv[1])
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
    # each leaf object's own data blocks (ZAP leaves, fat blocks, ...) are real
    # vdev regions; add their blkptrs directly (they are leaves, not meta trees).
    for oid in sorted(objs):
        d = objs[oid]
        for i in range(d[3]):
            bp = M.decode_blkptr(d, 64 + i * 128)
            if M.bp_is_valid(bp):
                w.add(bp)

    w.regions.sort()
    byms = {}
    for off, size in w.regions:
        byms.setdefault(off >> 24, []).append((off, size))
    tot = sum(s for _, s in w.regions)
    print(f"uber txg={txg}  live objects={len(objs)}  "
          f"distinct vdev0 regions={len(w.regions)}  total={tot} ({tot >> 10} KiB)")
    for ms in sorted(byms):
        regs = byms[ms]
        mstot = sum(s for _, s in regs)
        print(f"\nms{ms} (0x{ms << 24:x}..0x{(ms + 1) << 24:x}) : "
              f"{len(regs)} regions, {mstot >> 10} KiB")
        for off, size in regs:
            print(f"    off=0x{off:x}  size=0x{size:x}  (within-ms=0x{off - (ms << 24):x})")


if __name__ == "__main__":
    main()
