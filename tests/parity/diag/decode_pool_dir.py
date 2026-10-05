#!/usr/bin/env python3
"""Decode the MOS pool-directory ZAP (object 1) key/value pairs of a pool,
especially the 'root_dataset' key that C's dsl_pool_open uses to find the
pool's root dsl_dir object.

Usage: decode_pool_dir.py IMAGE [IMAGE2 ...]
"""
from __future__ import annotations
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))  # tests/parity (mos_dump, mos_deep)
import mos_dump as md  # noqa: E402
import mos_deep as deep  # noqa: E402


def dump(path: str) -> int:
    print(f"=== {path} ===")
    data = open(path, "rb").read()
    ub = md.find_best_ub(data)
    if ub is None:
        print("  (no valid uberblock)")
        return 1
    rootbp = ub["rootbp"]
    if md.is_hole(rootbp):
        print("  ub_rootbp HOLE")
        return 1
    rbp = md.parse_blkptr(rootbp)
    d0 = rbp["dvas"][0]
    if rbp["compress"] not in (0, 2):
        print(f"  *** root COMPRESSED (compress={rbp['compress']}) ***")
        return 1
    foff = md.DATA_START + d0["offset"]
    os_phys = data[foff:foff + d0["asize"]]
    meta = deep.decode_dnode(os_phys[:deep.DNODE_SIZE])
    arrays = deep.collect_arrays(data, meta)
    for a in arrays:
        for s in range(len(a) // deep.DNODE_SIZE):
            d = deep.decode_dnode(a[s * deep.DNODE_SIZE:(s + 1) * deep.DNODE_SIZE])
            if d is None:
                continue
            if (d["type"] == 0 and d["maxblkid"] == 0 and d["used"] == 0
                    and d["nblkptr"] == 0):
                continue
            if d["type_name"] != "OBJECT_DIRECTORY":
                continue
            blk = deep.read_at(data, d["blkptr0"])
            if blk is None:
                print(f"  obj {s} OBJECT_DIRECTORY block0 HOLE")
                continue
            micro = deep.decode_micro(blk)
            print(f"  obj {s}  OBJECT_DIRECTORY (pool dir) block0={len(blk)} B")
            if micro is None:
                print("    (not a micro-zap; raw head = %s)"
                      % blk[:48].hex())
                continue
            for (k, v, cd) in micro["entries"]:
                print(f"    {k} = {v}")
    print()
    return 0


def main(argv: list[str]) -> int:
    if not argv:
        print(__doc__.strip().splitlines()[0])
        return 2
    for p in argv:
        dump(p)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
