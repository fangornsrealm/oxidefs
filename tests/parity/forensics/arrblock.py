#!/usr/bin/env python3
"""arrblock.py — dump the L0 dnode-array block(s) covering a range of object
ids: L1/L0 DVAs + every slot's core, to verify slot alignment and to see
neighboring dnodes around the 'garbage' OBJ_ARR records."""
import sys
import struct

import os
sys.path.insert(0, os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "lifecycle")))
import lc_mos as M  # noqa: E402
from decode_mos import lz4_decompress as py_lz4  # noqa: E402


class MI:
    def __init__(self, legs):
        self.legs = legs

    @property
    def data(self):
        return self.legs[0].data

    def read(self, off, n):
        return self.legs[0].read(off, n)


def rblock(img, bp):
    asize, vdev, offset, gang = bp["dva"][0]
    if vdev >= len(img.legs):
        return None
    iv = img.legs[vdev]
    phys = offset + M.LABEL_START
    raw = iv.read(phys, max(asize, M.BLOCK))
    if asize == bp["lsize"]:
        return raw[:bp["lsize"]]
    if bp["comp"] == M.ZFS_COMPRESS_LZ4:
        bufsiz = struct.unpack_from(">I", raw, 0)[0]
        if bufsiz + 4 > len(raw) or bufsiz > 1 << 24:
            return None
        try:
            return py_lz4(raw[4:4 + bufsiz], bp["lsize"])
        except Exception:
            return None
    return raw[:bp["lsize"]]


def build(pool):
    import glob as _g
    legfiles = sorted(_g.glob(f"{pool}/leg*.img"))
    legs = [M.Image(p) for p in legfiles]
    img = MI(legs)
    ub_off, txg = M.find_uberblock(img)
    ub = img.read(ub_off, 1024)
    rootbp = M.decode_blkptr(ub, 40)
    rootblk = rblock(img, rootbp)
    meta = rootblk[0:512]
    nlvl, nblk, indshift = meta[2], meta[3], meta[1]
    print(f"meta root: nlevels={nlvl} nblk={nblk} indshift={indshift}")
    print(f"  rootblk head: {meta[0:16].hex(' ')} "
          f"type={meta[0]} indshift={meta[1]} nlvl={meta[2]} nblk={meta[3]} "
          f"flags={meta[7]:#x}")
    l0map = {}  # objid -> (dva, dnode_bytes)
    if nlvl == 2:
        nchild = 1 << (indshift - M.SPA_BLKPTRSHIFT)
        for i in range(nblk):
            l1bp = M.decode_blkptr(meta, 64 + i * 128)
            if not M.bp_is_valid(l1bp):
                print(f"  L1[{i}]: INVALID {l1bp['dva']}")
                continue
            dva0 = l1bp["dva"][0]
            print(f"  L1[{i}]: vdev={dva0[1]} off={dva0[2]:#x} "
                  f"asize={dva0[0]:#x} comp={l1bp['comp']} typ={l1bp['typ']} "
                  f"lv={l1bp['level']} nchild-cov=objs {i*nchild*32}.."
                  f"{i*nchild*32+nchild*32-1}")
            l1 = rblock(img, l1bp)
            if l1 is None:
                print(f"    !! failed to read L1 block")
                continue
            for j in range(nchild):
                cbp = M.decode_blkptr(l1, j * 128)
                if not M.bp_is_valid(cbp):
                    print(f"    L0[{j}]: INVALID (hole) objs "
                          f"{i*nchild*32+j*32}..{i*nchild*32+j*32+31}")
                    continue
                c0 = cbp["dva"][0]
                l0 = rblock(img, cbp)
                if l0 is None:
                    print(f"    L0[{j}]: vdev={c0[1]} off={c0[2]:#x} READ FAIL "
                          f"objs {i*nchild*32+j*32}..{i*nchild*32+j*32+31}")
                    continue
                base = i * nchild * 32 + j * 32
                print(f"    L0[{j}]: vdev={c0[1]} off={c0[2]:#x} "
                      f"asize={c0[0]:#x} comp={cbp['comp']} "
                      f"objs {base}..{base+31}")
                for s in range(32):
                    d = l0[s * 512:(s + 1) * 512]
                    if M.is_live_dnode(d):
                        l0map[base + s] = (cbp["dva"][0], d)
    return l0map, txg


def dump(pool, rng):
    l0map, txg = build(pool)
    print(f"live dnodes: {len(l0map)}")
    print(f"--- object cores for {rng[0]}..{rng[1]} ---")
    for o in range(*rng):
        if o not in l0map:
            print(f"  obj {o:4d}: <dead/absent>")
            continue
        dva, d = l0map[o]
        used = struct.unpack_from("<Q", d, 24)[0]
        maxb = struct.unpack_from("<Q", d, 16)[0]
        bsec = struct.unpack_from("<H", d, 8)[0]
        blen = struct.unpack_from("<H", d, 10)[0]
        print(f"  obj {o:4d}: type={d[0]:2d} ind={d[1]} nlvl={d[2]} "
              f"nblk={d[3]} flags={d[7]:#x} bsec={bsec} blen={blen} "
              f"maxb={maxb} used={used:#x}  [on vdev {dva[1]} @{dva[2]:#x}]")


if __name__ == "__main__":
    # arrblock.py POOLDIR [LO HI [LO HI ...]]
    # POOLDIR = dir containing leg_0.img [and leg_add_0.img for 2-mirror pools]
    pools = [a for a in sys.argv[1:] if not a.isdigit()]
    nums = [int(a) for a in sys.argv[1:] if a.isdigit()]
    if not pools:
        sys.exit("Usage: arrblock.py POOLDIR [LO HI ...]")
    if nums and len(nums) % 2 == 0:
        ranges = [(nums[i], nums[i + 1]) for i in range(0, len(nums), 2)]
    else:
        ranges = [(250, 262), (515, 527)]
    for p in pools:
        print(f"################ {p}")
        for r in ranges:
            dump(p, r)
