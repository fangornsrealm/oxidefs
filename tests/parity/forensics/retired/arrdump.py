#!/usr/bin/env python3
"""arrdump.py — dump raw dnode bytes of OBJ_ARR dnodes (metaslab arrays)
from both pools, and decode their 'blkptrs' with full field detail."""
import sys
import struct

sys.path.insert(0, "tests/parity/lifecycle")
sys.path.insert(0, "tests/parity/forensics")
import lc_mos as M  # noqa: E402
from decode_mos import lz4_decompress as py_lz4  # noqa: E402


def build(pool):
    legs = [M.Image(f"{pool}/leg_0.img"),
            M.Image(f"{pool}/leg_add_0.img")]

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

    img = MI(legs)
    ub_off, txg = M.find_uberblock(img)
    ub = img.read(ub_off, 1024)
    rootbp = M.decode_blkptr(ub, 40)
    rootblk = rblock(img, rootbp)
    meta = rootblk[0:512]
    nlvl, nblk, indshift = meta[2], meta[3], meta[1]
    objs = {}

    def dnodes_in(l0, base):
        for s in range(32):
            d = l0[s * 512:(s + 1) * 512]
            if M.is_live_dnode(d):
                objs[base + s] = d

    if nlvl == 2:
        nchild = 1 << (indshift - M.SPA_BLKPTRSHIFT)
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
                l0 = rblock(img, cbp)
                if l0 is None:
                    continue
                dnodes_in(l0, base + j * 32)
    return objs, txg


def show(pool, arr_objs):
    objs, txg = build(pool)
    print(f"\n######## {pool} txg={txg}")
    for o in arr_objs:
        if o not in objs:
            print(f"  obj {o}: NOT IN objs")
            continue
        d = objs[o]
        print(f"\n  == obj {o}: dnode_phys head 32B ==")
        print("   ", d[0:32].hex(" "))
        print(f"    type={d[0]} indshift={d[1]} nlvl={d[2]} nblk={d[3]} "
              f"btype={d[4]} cks={d[5]} comp={d[6]} flags={d[7]:#x} "
              f"datablkszsec={struct.unpack_from('<H', d, 8)[0]} "
              f"bonuslen={struct.unpack_from('<H', d, 10)[0]} "
              f"extra={d[12]} maxblkid={struct.unpack_from('<Q', d, 16)[0]} "
              f"used={struct.unpack_from('<Q', d, 24)[0]:#x}")
        for k in range(d[3]):
            raw16 = d[64 + k * 128:64 + k * 128 + 16]
            w0 = struct.unpack_from("<Q", raw16, 0)[0]
            w1 = struct.unpack_from("<Q", raw16, 8)[0]
            bp = M.decode_blkptr(d, 64 + k * 128)
            print(f"    blk{k} raw w0=0x{w0:016x} w1=0x{w1:016x}")
            print(f"      decoded: asize={bp['dva'][0][0]:#x} vdev={bp['dva'][0][1]} "
                  f"off={bp['dva'][0][2]:#x} lsize={bp['lsize']} "
                  f"comp={bp['comp']} typ={bp['typ']} lv={bp['level']}")
            print(f"      alt: w0&0x7FFFFF={w0&0x7FFFFF:#x} "
                  f"w0>>24&0xFF={(w0>>24)&0xFF:#x} w0>>32={w0>>32:#x}")
            print(f"          w1>>9={(w1>>9):#x} w1>>32={(w1>>32):#x} "
                  f"w1&0x7FFFFF={w1&0x7FFFFF:#x}")
        # also print raw tail region first 128 bytes
        print("    raw[64:192]:", d[64:192].hex(" "))


OXP = "tests/parity/lifecycle/results/work/lc_mirror_ox"
CP = "tests/parity/lifecycle/results/work/lc_mirror_zfs"
show(OXP, [133, 257])
show(CP, [256, 521])
