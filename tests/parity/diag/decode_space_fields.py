#!/usr/bin/env python3
"""Decode the dsl_dir / dsl_dataset space fields (with real values) in a pool's
on-disk MOS. Reuses mos_dump / mos_deep helpers.

Usage: decode_space_fields.py IMAGE [IMAGE2 ...]
"""
from __future__ import annotations
import os
import struct
import sys

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))  # tests/parity (mos_dump, mos_deep)
import mos_dump as md  # noqa: E402
import mos_deep as deep  # noqa: E402

ONES = 0xFFFFFFFFFFFFFFFF


def q(buf: bytes, off: int) -> int | None:
    if off + 8 <= len(buf):
        return struct.unpack_from("<Q", buf, off)[0]
    return None/home/alexander/zfs/oxidefs/90_MISSING_TESTS.md


def fmt(v: int | None) -> str:
    if v is None:
        return "?"
    if v == ONES:
        return f"{v}  *** ALL-ONES ***"
    return str(v)


def dump(path: str) -> int:
    print(f"=== {path} ===")
    data = open(path, "rb").read()
    ub = md.find_best_ub(data)
    if ub is None:
        print("  (no valid uberblock)")
        return 1
    rootbp = ub["rootbp"]
    if md.is_hole(rootbp):
        print("  ub_rootbp is a HOLE")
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

    def dnodes():
        for a in arrays:
            for s in range(len(a) // deep.DNODE_SIZE):
                d = deep.decode_dnode(a[s * deep.DNODE_SIZE:(s + 1) * deep.DNODE_SIZE])
                if d is None:
                    continue
                if (d["type"] == 0 and d["maxblkid"] == 0 and d["used"] == 0
                        and d["nblkptr"] == 0):
                    continue
                yield s, d

    objs = list(dnodes())
    print(f"  meta dnode (obj 0): used={meta['used']}  "
          f"objects={len(objs)}")

    # Build objid -> dnode map for cross-refs.
    dmap = {s: d for (s, d) in objs}

    def decode_dir(buf: bytes) -> None:
        print(f"        [dsl_dir]  creation={fmt(q(buf,0))} "
              f"head_ds={fmt(q(buf,8))} parent={fmt(q(buf,16))} "
              f"origin={fmt(q(buf,24))} child_map={fmt(q(buf,32))}")
        print(f"                used_bytes={fmt(q(buf,40))} "
              f"comp={fmt(q(buf,48))} uncomp={fmt(q(buf,56))}")
        print(f"                quota={fmt(q(buf,64))} "
              f"rsrv={fmt(q(buf,72))} props_zap={fmt(q(buf,80))} "
              f"deleg_zap={fmt(q(buf,88))} flags={fmt(q(buf,96))}")
        ubd = [fmt(q(buf, 104 + 8 * i)) for i in range(5)]
        print(f"                used_breakdown[head,snap,child,childrsrv,refrsrv]"
              f"= {ubd}")
        print(f"                clones={fmt(q(buf,144))}")

    def decode_ds(buf: bytes) -> None:
        print(f"        [ds_phys]  dir_obj={fmt(q(buf,0))} "
              f"num_children={fmt(q(buf,40))} "
              f"create_txg={fmt(q(buf,56))}")
        print(f"                 ref_bytes={fmt(q(buf,72))} "
              f"comp={fmt(q(buf,80))} uncomp={fmt(q(buf,88))} "
              f"unique={fmt(q(buf,96))}")
        print(f"                 fsid={q(buf,104)} guid={fmt(q(buf,112))} "
              f"flags={fmt(q(buf,120))}")

    for (s, d) in objs:
        tname = d["type_name"]
        if tname not in ("DSL_DIR", "DSL_DATASET"):
            continue
        print(f"\n  obj {s}  {tname}  dn_used={fmt(d['used'])} "
              f"bonuslen={d['bonuslen']}")
        if d["bonuslen"] >= 8:
            buf = d["bonus"]
            if tname == "DSL_DIR":
                decode_dir(buf)
            elif tname == "DSL_DATASET":
                decode_ds(buf)
                # The head dir for this dataset is obj ds_dir_obj.
                ds_dir_obj = q(buf, 0)
                if ds_dir_obj in dmap:
                    dd = dmap[ds_dir_obj]
                    if dd["bonuslen"] >= 8:
                        print(f"        -> head dir obj {ds_dir_obj}:")
                        decode_dir(dd["bonus"])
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
