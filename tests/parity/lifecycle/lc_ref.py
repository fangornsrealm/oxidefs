#!/usr/bin/env python3
"""lc_ref.py — search a raw vdev image for 8-byte LE occurrences of given
object ids; report physical offset + which MOS block contains them.

Used to locate where the 8 C space-map object ids are referenced on disk.
"""
import struct
import sys

sys.path.insert(0, ".")
import lc_mos as M  # noqa: E402

LABEL_START = 0x400000


def main():
    if len(sys.argv) < 3:
        print(__doc__)
        sys.exit(1)
    imgpath = sys.argv[1]
    targets = [int(x) for x in sys.argv[2:]]
    tset = set(targets)

    img = M.Image(imgpath)
    data = img.data
    n = len(data)

    ub_off, txg = M.find_uberblock(img)
    ub = data[ub_off:ub_off + 1024]
    rootbp = M.decode_blkptr(ub, 40)
    rootblk = M.read_block(img, rootbp)
    meta = rootblk[0:512]
    objs = dict(M.walk_dnode_tree(img, meta))

    # Build a map: physical offset -> (obj, blkid) for every MOS data block
    physmap = {}
    for oid, d in objs.items():
        for i in range(d[3]):
            bp = M.decode_blkptr(d, 64 + i * 128)
            if not M.bp_is_valid(bp):
                continue
            asize, vdev, offset, gang = bp["dva"][0]
            if vdev != 0:
                continue
            phys = offset + LABEL_START
            blklen = bp["lsize"]
            for off in range(phys, phys + blklen, 8):
                physmap[off] = (oid, i)

    print(f"image={imgpath} txg={txg} objects={len(objs)}")
    print(f"searching for object ids: {targets}")
    print()
    for t in targets:
        needle = struct.pack("<Q", t)
        hits = []
        off = data.find(needle)
        while off != -1:
            ctx = physmap.get(off)
            # only count 8-aligned hits (already guaranteed by find on 8-byte?
            # no - find can match anywhere; enforce alignment)
            if off % 8 == 0:
                hits.append((off, ctx))
            off = data.find(needle, off + 1)
        # dedup by (off,ctx)
        uniq = {}
        for off, ctx in hits:
            uniq.setdefault((off, ctx), None)
        shown = 0
        for (off, ctx), _ in sorted(uniq.items()):
            octx = ctx[0] if ctx else "-"
            print(f"  {t}: phys=0x{off:x} (rel=0x{off - LABEL_START:x}) "
                  f"blk={ctx} obj={octx}")
            shown += 1
            if shown >= 12:
                print(f"  {t}: ... (+{len(uniq) - shown} more)")
                break
        if not uniq:
            print(f"  {t}: NOT FOUND as LE u64 anywhere")


if __name__ == "__main__":
    main()
