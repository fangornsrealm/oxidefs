#!/usr/bin/env python3
"""Scratch: dump the 4 labels (uberblocks + config + rootbp target) of a
vdev file, to diagnose C-import failures on oxide-created pools.

Usage:  dump_labels.py IMAGE [IMAGE ...]
"""

from __future__ import annotations

import os
import struct
import sys

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))  # tests/parity (label_compare, nvlist_xdr)
import label_compare as lc  # noqa: E402
import nvlist_xdr  # noqa: E402

LABEL_START = 4 * 1024 * 1024  # VDEV_LABEL_START_SIZE


def dump_rootbp(data: bytes, size: int, rootbp_hex: str, indent: str) -> None:
    rb = bytes.fromhex(rootbp_hex)
    w0, w1 = struct.unpack_from("<2Q", rb, 0)
    asize = (w0 & 0xFFFFFF) << 9
    vdev = (w0 >> 32) & 0xFFFFFF
    offset = (w1 & ((1 << 63) - 1)) << 9
    gang = bool(w1 >> 63)
    prop, prop2, pad = struct.unpack_from("<3Q", rb, 48)
    birth0, birth1 = struct.unpack_from("<2Q", rb, 72)
    fill = struct.unpack_from("<Q", rb, 88)[0]
    csum = struct.unpack_from("<4Q", rb, 96)
    print(
        f"{indent}rootbp: dva0=(vdev={vdev} off=0x{offset:x} asize=0x{asize:x} gang={gang})"
    )
    print(
        f"{indent}        prop=0x{prop:x} prop2=0x{prop2:x} pad=0x{pad:x}"
        f" birth=({birth0},{birth1}) fill={fill}"
    )
    print(f"{indent}        csum={csum[0]:08x} {csum[1]:08x} {csum[2]:08x} {csum[3]:08x}")
    if offset == 0 and asize == 0:
        print(f"{indent}        (HOLE — zero DVA)")
        return
    pos = LABEL_START + offset
    if pos + asize > size:
        print(f"{indent}        target @ 0x{pos:x} OUT OF BOUNDS (size 0x{size:x})")
        return
    blk = data[pos : pos + asize]
    nz = sum(1 for b in blk if b)
    print(f"{indent}        block @ 0x{pos:x}: asize=0x{asize:x} nonzero={nz}/{len(blk)}")
    print(f"{indent}        head32: {blk[:32].hex()}")
    print(f"{indent}        tail32: {blk[-32:].hex()}")


def dump(path: str) -> None:
    size = os.path.getsize(path)
    data = open(path, "rb").read()
    print(f"=== {path} (size 0x{size:x} = {size})")
    offsets = lc.label_offsets(size)
    best = None
    for l, off in enumerate(offsets):
        ring = data[off + lc.RING_OFFSET : off + lc.RING_OFFSET + lc.RING_SIZE]
        ub = lc.parse_uberblock(ring)
        if ub is None:
            print(f"  label {l} @ 0x{off:x}: no uberblock")
            continue
        if best is None or (ub["ub_txg"], ub["ub_timestamp"]) > (
            best[1]["ub_txg"],
            best[1]["ub_timestamp"],
        ):
            best = (l, ub)
        print(
            f"  label {l} @ 0x{off:x}: txg={ub['ub_txg']} version={ub['ub_version']}"
            f" ts={ub['ub_timestamp']} guid_sum=0x{ub['ub_guid_sum']:x}"
            f" rootbp_head={ub['ub_rootbp'][:24]}..."
        )
        dump_rootbp(data, size, ub["ub_rootbp"], "        ")
    # config nvlist from label 0
    off = offsets[0]
    cfg = data[off + lc.CONFIG_OFFSET : off + lc.CONFIG_OFFSET + lc.CONFIG_SIZE]
    try:
        nv = nvlist_xdr.decode_nvlist(cfg)
    except Exception as e:  # noqa: BLE001
        print(f"  config: decode failed: {e}")
        return
    keep = {}
    for k, v in nv.items():
        if k == "vdev_tree":
            keep[k] = {
                kk: vv
                for kk, vv in v.items()
                if kk in ("type", "guid", "path", "create_txg", "metaslab_array", "ashift", "psize")
            }
        else:
            keep[k] = v
    print(f"  config: {keep}")
    # data region non-zero map (first 16 MiB, 64 KiB resolution)
    step = 64 * 1024
    nz_map = []
    for i in range(0, min(size, 16 * 1024 * 1024), step):
        if any(data[i : i + step]):
            nz_map.append(f"0x{i:x}")
    print(f"  data non-zero 64K regions: {nz_map if nz_map else '(all zero)'}")


if __name__ == "__main__":
    for p in sys.argv[1:]:
        dump(p)
