#!/usr/bin/env python3
"""walk_dbg.py — walk the OX/C mirror MOS meta tree, printing every block
DVA as it is read, stopping at the first implausible one."""
import struct
import sys

import os
sys.path.insert(0, os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "lifecycle")))
import lc_mos as M  # noqa: E402
from decode_mos import lz4_decompress as py_lz4  # noqa: E402

pool = sys.argv[1]


def leg_for(vdev):
    import os
    if vdev == 0:
        cands = ["leg_0", "leg_1"]
    else:
        cands = ["leg_add_0", "leg_add_1", "leg_1"]
    for c in cands:
        p = f"{pool}/{c}.img"
        if os.path.exists(p):
            return p, c
    raise SystemExit(f"no leg for vdev {vdev}")


img0 = M.Image(f"{pool}/leg_0.img")
ub_off, txg = M.find_uberblock(img0)
ub = img0.read(ub_off, 1024)
rootbp = M.decode_blkptr(ub, 40)
r = rootbp["dva"][0]
print(f"uber txg={txg}; rootbp DVA0 vdev={r[1]} off=0x{r[2]:x} asize={r[0]:#x}")
path, name = leg_for(r[1])
raw = open(path, "rb").read()
phys = r[2] + M.LABEL_START
bufsiz = struct.unpack_from(">I", raw, phys)[0]
rootblk = py_lz4(raw[phys + 4:phys + 4 + bufsiz], rootbp["lsize"])
meta = rootblk[0:512]
nlvl = meta[2]
nblk = meta[3]
indshift = meta[1]
print(f"meta dnode: nlvl={nlvl} nblk={nblk} indshift={indshift}")
epbs = indshift - 7
nchild = 1 << epbs
print(f"nchild per L1 = {nchild}")

_legcache = {}


def leg_bytes(vdev):
    if vdev not in _legcache:
        p, _ = leg_for(vdev)
        _legcache[vdev] = open(p, "rb").read()
    return _legcache[vdev]


def rd(vdev, asize, offset, lsize, comp, what):
    name = leg_for(vdev)[1]
    data = leg_bytes(vdev)
    phys = offset + M.LABEL_START
    if asize == lsize:
        body = data[phys:phys + asize]
        print(f"  {what}: vdev={vdev} off=0x{offset:x} asize={asize:#x} "
              f"[{name}] UNCOMP head={body[:8].hex(' ')}")
        return body
    bs = struct.unpack_from(">I", data, phys)[0]
    if bs + 4 > asize:
        print(f"  {what}: vdev={vdev} off=0x{offset:x} asize={asize:#x} "
              f"[{name}] BAD lz4 header bufsiz=0x{bs:x} raw={data[phys:phys+16].hex(' ')}")
        return None
    try:
        body = py_lz4(data[phys + 4:phys + 4 + bs], lsize)
    except Exception as e:
        print(f"  {what}: vdev={vdev} off=0x{offset:x} asize={asize:#x} "
              f"[{name}] LZ4 FAIL {e}")
        return None
    print(f"  {what}: vdev={vdev} off=0x{offset:x} asize={asize:#x} "
          f"[{name}] lz4 ok head={body[:8].hex(' ')}")
    return body


if nlvl == 2:
    for i in range(nblk):
        l1bp = M.decode_blkptr(meta, 64 + i * 128)
        a, v, o, g = l1bp["dva"][0]
        if a == 0:
            print(f"L1[{i}]: hole")
            continue
        l1 = rd(v, a, o, l1bp["lsize"], l1bp["comp"], f"L1[{i}]")
        if l1 is None:
            break
        for j in range(nchild):
            cbp = M.decode_blkptr(l1, j * 128)
            a, v, o, g = cbp["dva"][0]
            if a == 0:
                continue
            body = rd(v, a, o, cbp["lsize"], cbp["comp"], f"A[{i}][{j}]")
            if body is None:
                sys.exit(1)
elif nlvl == 1:
    for i in range(nblk):
        cbp = M.decode_blkptr(meta, 64 + i * 128)
        a, v, o, g = cbp["dva"][0]
        if a == 0:
            continue
        body = rd(v, a, o, cbp["lsize"], cbp["comp"], f"A[{i}]")
        if body is None:
            sys.exit(1)
