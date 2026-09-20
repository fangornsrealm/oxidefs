#!/usr/bin/env python3
"""Scratch: decode the oxide DmuSuperblock (pool offset 0) of a vdev image.

Prints the allocator state (cursor / free list), the objset registry
(object -> dnode-record offset), and — for each dnode record — its
dn_blkptr data-block offsets, so the full in-use offset map can be
compared against the C-MOS blocks (uberblock rootbp chain).

Usage:  _scratch_decode_sb.py IMAGE [IMAGE ...]
"""

from __future__ import annotations

import os
import struct
import sys

MAGIC = 0x3231_3455_4D44_584F
LABEL_START = 4 * 1024 * 1024


def decode_sb(data: bytes, pos: int) -> dict:
    v = []
    v.append(struct.unpack_from("<Q", data, pos)[0])
    fields = [
        "magic",
        "version",
        "vdev_size",
        "data_start",
        "data_end",
        "cursor",
    ]
    vals = {}
    for i, name in enumerate(fields):
        vals[name] = struct.unpack_from("<Q", data, pos + 8 * i)[0]
    pos += 8 * len(fields)
    nfree = struct.unpack_from("<I", data, pos)[0]
    pos += 4
    free = []
    for _ in range(nfree):
        off, sz = struct.unpack_from("<2Q", data, pos)
        free.append((off, sz))
        pos += 16
    next_objset = struct.unpack_from("<Q", data, pos)[0]
    pos += 8
    nobjsets = struct.unpack_from("<I", data, pos)[0]
    pos += 4
    objsets = []
    for _ in range(nobjsets):
        sid = struct.unpack_from("<Q", data, pos)[0]
        pos += 8
        blocksize, quota, used = struct.unpack_from("<3Q", data, pos)
        pos += 24
        nobjs = struct.unpack_from("<I", data, pos)[0]
        pos += 4
        objects = []
        for _ in range(nobjs):
            objid, doff = struct.unpack_from("<2Q", data, pos)
            objects.append((objid, doff))
            pos += 16
        objsets.append(
            {
                "id": sid,
                "blocksize": blocksize,
                "quota": quota,
                "used": used,
                "objects": objects,
            }
        )
    vals["free"] = free
    vals["next_objset_id"] = next_objset
    vals["objsets"] = objsets
    return vals


def decode_dnode(data: bytes, pos: int) -> dict:
    dn_type = data[pos]
    indshift = data[pos + 1]
    nlevels = data[pos + 2]
    nblkptr = data[pos + 3]
    datablkszsec, bonuslen = struct.unpack_from("<2H", data, pos + 8)
    extra_slots = data[pos + 12]
    maxblkid, used = struct.unpack_from("<2Q", data, pos + 16)
    # tail: nblkptr top-level blkptrs at [64, 64 + 128*nblkptr)
    bp = []
    for i in range(nblkptr):
        w0, w1 = struct.unpack_from("<2Q", data, pos + 64 + i * 128)
        asize = (w0 & 0xFFFFFF) << 9
        vdev = (w0 >> 32) & 0xFFFFFF
        off = (w1 & ((1 << 63) - 1)) << 9
        bp.append((asize, vdev, off))
    return {
        "type": dn_type,
        "indshift": indshift,
        "nlevels": nlevels,
        "nblkptr": nblkptr,
        "datablkszsec": datablkszsec,
        "bonuslen": bonuslen,
        "extra_slots": extra_slots,
        "maxblkid": maxblkid,
        "used": used,
        "blkptr": bp,
    }


def dump(path: str) -> None:
    size = os.path.getsize(path)
    data = open(path, "rb").read()
    print(f"=== {path} (size 0x{size:x})")
    pos = LABEL_START  # superblock at pool offset 0
    sb = decode_sb(data, pos)
    if sb["magic"] != MAGIC:
        print(f"  BAD MAGIC 0x{sb['magic']:x}")
        return
    print(f"  version={sb['version']} vdev_size=0x{sb['vdev_size']:x}")
    print(f"  data_start=0x{sb['data_start']:x} data_end=0x{sb['data_end']:x}")
    print(f"  cursor=0x{sb['cursor']:x}")
    print(f"  free list: {[(f'0x{o:x}', f'0x{s:x}') for o, s in sb['free']] or '(none)'}")
    for os_ in sb["objsets"]:
        print(
            f"  objset {os_['id']}: blocksize=0x{os_['blocksize']:x} "
            f"used=0x{os_['used']:x} objects={len(os_['objects'])}"
        )
        inuse = []
        for objid, doff in sorted(os_["objects"]):
            dpos = LABEL_START + doff
            dn = decode_dnode(data, dpos)
            blocks = [
                (b[0], b[2]) for b in dn["blkptr"]
            ]  # (asize, pool-offset) of each top-level block
            # two-level: if nlevels > 1, top-level blocks are interior
            inuse.append((objid, doff, dn["type"], dn["nlevels"], blocks))
        for objid, doff, typ, nlevels, blocks in inuse:
            blks = ", ".join(f"0x{o:x}(a=0x{a:x})" for a, o in blocks) or "-"
            print(
                f"    obj {objid:3d} rec@0x{doff:x} type={typ} "
                f"nlevels={nlevels} blocks=[{blks}]"
            )


if __name__ == "__main__":
    for p in sys.argv[1:]:
        dump(p)
