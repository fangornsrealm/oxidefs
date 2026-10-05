#!/usr/bin/env python3
"""Dump a MOS object's raw 512-B dnode (core + blkptr/bonus tail) with hex, so we
can see exactly where the all-ones / zero bytes are. Reuses mos_dump/mos_deep.

Usage: dump_dnode.py IMAGE OBJID [OBJID ...]
"""
from __future__ import annotations
import os
import struct
import sys

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))  # tests/parity (mos_dump, mos_deep)
import mos_dump as md   # noqa: E402
import mos_deep as deep  # noqa: E402


def q(buf, off):
    return struct.unpack_from("<Q", buf, off)[0]


def hexq(buf, off, n):
    return buf[off:off + n].hex()


def main(argv):
    path = argv[0]
    objids = [int(x) for x in argv[1:]]
    data = open(path, "rb").read()
    ub = md.find_best_ub(data)
    if ub is None:
        print("no valid uberblock")
        return 1
    rootbp = ub["rootbp"]
    rbp = md.parse_blkptr(rootbp)
    d0 = rbp["dvas"][0]
    if rbp["compress"] not in (0, 2):
        print(f"*** root COMPRESSED (compress={rbp['compress']}) — use zdb ***")
        return 1
    foff = md.DATA_START + d0["offset"]
    os_phys = data[foff:foff + d0["asize"]]
    meta = deep.decode_dnode(os_phys[:deep.DNODE_SIZE])
    arrays = deep.collect_arrays(data, meta)
    print(f"meta nlevels={meta['nlevels']} arrays={len(arrays)} "
          f"slots={sum(len(a)//deep.DNODE_SIZE for a in arrays)}")
    for a in arrays:
        for s in range(len(a) // deep.DNODE_SIZE):
            if s not in objids:
                continue
            d = a[s * deep.DNODE_SIZE:(s + 1) * deep.DNODE_SIZE]
            blen = deep._core_field(d, "bonuslen")
            print(f"\n=== obj {s}  (array slot {s}, {len(d)} B) bonuslen={blen} ===")
            print("  core[0:64]   =", d[0:64].hex())
            print(f"  type={d[0]} nlevels={d[2]} nblkptr={d[3]} "
                  f"bonustype={d[4]} compress={d[6]} flags={d[7]}")
            print(f"  datablkszsec={struct.unpack_from('<H', d, 8)[0]} "
                  f"bonuslen={blen} extra_slots={q(d,12)} "
                  f"maxblkid={q(d,16)} used={q(d,24)}")
            print(f"  blkptr0[64:192]  = {d[64:192].hex()}")
            # bonus per the standard layout: offset 192, length bonuslen
            bonus = d[192:192 + blen]
            print(f"  bonus[192:192+{blen}] (first 128B) = {bonus[:128].hex()}")
            if blen >= 48:
                print("   as dsl_dir_phys: creation=%d head_ds=%d parent=%d "
                      "origin=%d child_map=%d used_bytes=%d" % (
                          q(bonus, 0), q(bonus, 8), q(bonus, 16), q(bonus, 24),
                          q(bonus, 32), q(bonus, 40)))
            # Also: what if the bonus were at offset 64 (OxideFS alt layout)?
            alt = d[64:64 + blen]
            if blen >= 48:
                print("   IF bonus@64:  creation=%d head_ds=%d parent=%d "
                      "origin=%d child_map=%d used_bytes=%d" % (
                          q(alt, 0), q(alt, 8), q(alt, 16), q(alt, 24),
                          q(alt, 32), q(alt, 40)))
            # Find any all-ones 8-byte runs
            for off in range(0, len(d) - 8, 8):
                if q(d, off) == 0xFFFFFFFFFFFFFFFF:
                    print(f"   *** ALL-ONES u64 at dnode offset {off} ***")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
