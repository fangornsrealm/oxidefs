#!/usr/bin/env python3
"""mosdump.py — multi-vdev (mirror) MOS + space-map + array decoder.

Usage: mosdump.py POOLDIR [OBJID ...]
  POOLDIR must contain leg_0.img .. leg_N.img (vdev i = leg_i.img).

Monkeypatches lc_mos.read_block so blocks on any vdev resolve to the
matching leg image (mirror legs hold identical copies; we just need
vdev index consistency).
"""
import sys
import struct

import os
sys.path.insert(0, os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "lifecycle")))
import lc_mos as M  # noqa: E402
from decode_mos import lz4_decompress as py_lz4  # noqa: E402  (fork modern-LZ4)


class MultiImg:
    def __init__(self, legs):
        self.legs = legs

    @property
    def data(self):
        return self.legs[0].data

    def read(self, off, n):
        return self.legs[0].read(off, n)

    def block_at(self, off):
        return self.legs[0].block_at(off)


def mread_block(img, bp):
    asize, vdev, offset, gang = bp["dva"][0]
    if vdev >= len(img.legs):
        raise RuntimeError(f"vdev {vdev} >= {len(img.legs)} legs")
    iv = img.legs[vdev]
    phys = offset + M.LABEL_START
    raw = iv.read(phys, max(asize, M.BLOCK))
    if asize == bp["lsize"]:
        return raw[:bp["lsize"]]
    if bp["comp"] == M.ZFS_COMPRESS_LZ4:
        bufsiz = struct.unpack_from(">I", raw, 0)[0]
        if bufsiz + 4 > len(raw):
            raise RuntimeError(f"lz4 header {bufsiz:#x} exceeds asize {asize:#x}")
        return py_lz4(raw[4:4 + bufsiz], bp["lsize"])
    raise RuntimeError(f"unknown compression {bp['comp']}")


M.read_block = mread_block  # patch all in-module call sites too


def obj_body(img, d):
    """Concatenated decompressed blocks of an object (holes zero-filled)."""
    out = bytearray()
    for i in range(d[3]):
        bp = M.decode_blkptr(d, 64 + i * 128)
        if not M.bp_is_valid(bp):
            out += b"\x00" * (1 << (14 - 9))
            continue
        out += M.read_block(img, bp)
    return bytes(out)


def pick_leg(pool_dir, candidates):
    import os
    for c in candidates:
        p = f"{pool_dir}/{c}.img"
        if os.path.exists(p):
            return M.Image(p)
    return None


def main():
    pool_dir = sys.argv[1]
    want = set(int(x) for x in sys.argv[2:]) or None

    # vdev id in a DVA = top-level vdev index (0 = first top, 1 = second).
    # Mirror leaves are identical copies, so any leg file per top works.
    legs = [
        pick_leg(pool_dir, ["leg_0", "leg_1"]),
        pick_leg(pool_dir, ["leg_add_0", "leg_add_1", "leg_1"]),
    ]
    img = MultiImg([l for l in legs if l is not None])
    ub_off, txg = M.find_uberblock(img)
    ub = img.read(ub_off, 1024)
    rootbp = M.decode_blkptr(ub, 40)
    rootblk = M.read_block(img, rootbp)
    meta = rootblk[0:512]
    objs = dict(M.walk_dnode_tree(img, meta))
    print(f"== {pool_dir}  uber txg={txg}  live objects={len(objs)}")
    for o in sorted(objs):
        d = objs[o]
        blen = struct.unpack_from("<H", d, 10)[0]
        used = struct.unpack_from("<Q", d, 24)[0]
        tag = " *" if (want and o in want) else ""
        print(f"  obj={o:4d} type={d[0]:3d}({M.dmu_ot_name(d[0])}) nblk={d[3]:2d} "
              f"bonus={blen:4d} used={used:#x}{tag}")

    import lc_sm as S  # noqa: E402

    print("\n== space maps (type=8) ==")
    for o in sorted(o for o, d in objs.items() if d[0] == 8):
        d = objs[o]
        nb = d[3]
        so, sl, sa, hist = S.bonus_decode(d, nb)
        hzn = [(i, hist[i]) for i in range(32) if hist[i]]
        print(f"obj={o} nblk={nb} smp_length={sl:#x} ({sl >> 20}MiB) "
              f"smp_alloc={sa:#x} ({sa >> 20}MiB)")
        print(f"  histogram(nonzero): {hzn}")
        if nb == 0:
            print("  (no body)")
            continue
        data = obj_body(img, d)
        ents = S.decode_entries(data, sl)
        au = sum(e["run"] for e in ents if e["kind"] in ("E", "2W") and e["type"] == 0)
        fu = sum(e["run"] for e in ents if e["kind"] in ("E", "2W") and e["type"] == 1)
        minoff = min((e["offset"] for e in ents if e["kind"] in ("E", "2W")), default=0)
        maxoff = max((e["offset"] + e["run"] for e in ents if e["kind"] in ("E", "2W")), default=0)
        print(f"  entries={len(ents)} alloc_units={au:#x} free_units={fu:#x} "
              f"units_range=[{minoff:#x},{maxoff:#x})")
        print(S.show_raw(ents))

    print("\n== uint64-array candidates (OBJ_ARR=3, OTN_UINT64_M=195) ==")
    for o in sorted(objs):
        d = objs[o]
        t = d[0]
        if t not in (3, 195):
            continue
        blen = struct.unpack_from("<H", d, 10)[0]
        body = obj_body(img, d)
        nvals = len(body) // 8
        vals = [struct.unpack_from("<Q", body, i * 8)[0] for i in range(nvals)]
        live = [v for v in vals if v != 0]
        print(f"obj={o} type={t}({M.dmu_ot_name(t)}) nblk={d[3]} bonus={blen} "
              f"nvals={nvals} live={len(live)}")
        for v in live:
            msid = (v >> 32) & 0xFFFFFFFF
            off = v & 0xFFFFFFFF
            print(f"    value={v:#018x}  msid={msid:#x}  offset=0x{off:x} "
                  f"({off >> 20}MiB)")


if __name__ == "__main__":
    main()
