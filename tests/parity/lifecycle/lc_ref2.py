#!/usr/bin/env python3
"""lc_ref2.py — search ALL decompressed MOS data blocks for 8-byte
occurrences (LE and BE) of the given object ids.

Reports, for each target id, every (object, block, in-block offset) where it
appears. This finds references even inside LZ4-compressed blocks.
"""
import struct
import sys

sys.path.insert(0, ".")
import lc_mos as M  # noqa: E402


def main():
    if len(sys.argv) < 3:
        print(__doc__)
        sys.exit(1)
    imgpath = sys.argv[1]
    targets = [int(x) for x in sys.argv[2:]]

    img = M.Image(imgpath)
    ub_off, txg = M.find_uberblock(img)
    ub = img.read(ub_off, 1024)
    rootbp = M.decode_blkptr(ub, 40)
    meta = M.read_block(img, rootbp)[:512]
    objs = dict(M.walk_dnode_tree(img, meta))

    print(f"image={imgpath} txg={txg} objects={len(objs)}")
    print(f"searching for object ids: {targets}")
    print()

    for t in targets:
        le = struct.pack("<Q", t)
        be = struct.pack(">Q", t)
        le_hits = []
        be_hits = []
        for oid, d in objs.items():
            for i in range(d[3]):
                bp = M.decode_blkptr(d, 64 + i * 128)
                if not M.bp_is_valid(bp):
                    continue
                try:
                    data = M.read_block(img, bp)
                except Exception as e:  # noqa: BLE001
                    continue
                off = data.find(le)
                while off != -1:
                    le_hits.append((oid, i, off))
                    off = data.find(le, off + 1)
                off = data.find(be)
                while off != -1:
                    be_hits.append((oid, i, off))
                    off = data.find(be, off + 1)
        if not le_hits and not be_hits:
            print(f"  {t}: NOT FOUND in any decompressed MOS block")
        if le_hits:
            print(f"  {t}: LE hits (obj,blk,off): "
                  f"{le_hits[:8]}{' ...' if len(le_hits) > 8 else ''}")
        if be_hits:
            print(f"  {t}: BE hits (obj,blk,off): "
                  f"{be_hits[:8]}{' ...' if len(be_hits) > 8 else ''}")
    print("\nNOTE: obj self-bonus (smp_object) also matches LE; filter by context.")


if __name__ == "__main__":
    main()
