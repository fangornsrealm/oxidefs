#!/usr/bin/env python3
"""dbg_dva.py — dump raw DVA words + target-region bytes for ub rootbp and
first meta-tree blocks, across all leg files, for a pool dir."""
import struct
import sys

import os
sys.path.insert(0, os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "lifecycle")))
import lc_mos as M  # noqa: E402

pool = sys.argv[1]
names = ["leg_0", "leg_1", "leg_add_0", "leg_add_1"]
legs = []
for n in names:
    try:
        legs.append(M.Image(f"{pool}/{n}.img"))
    except FileNotFoundError:
        legs.append(None)
for L in legs:
    if L is not None:
        L.raw = L.data

ub_off, txg = M.find_uberblock(legs[0])
print(f"uber txg={txg} off=0x{ub_off:x}")
ub = legs[0].raw[ub_off:ub_off + 1024]
rootbp = M.decode_blkptr(ub, 40)
for i, (a, v, o, g) in enumerate(rootbp["dva"]):
    raw = ub[40 + i * 16:40 + (i + 1) * 16].hex(" ")
    print(f"  rootbp DVA[{i}]: asize={a:#x} vdev={v} offset=0x{o:x} gang={g}")
    print(f"     raw: {raw}")
phys = rootbp["dva"][0][2] + M.LABEL_START
print(f"  target phys=0x{phys:x} lsize={rootbp['lsize']} asize={rootbp['dva'][0][0]:#x} comp={rootbp['comp']}")
for k, L in enumerate(legs):
    if L is None:
        print(f"  leg_{k}: (absent)")
        continue
    print(f"  leg_{k}: {L.raw[phys:phys+32].hex(' ')}")
print()

# also print the raw meta dnode and its first two blkptrs raw
meta = legs[0].raw[phys:phys + 512]
print(f"meta dnode core: {meta[:32].hex(' ')}")
nlvl = meta[2]
nblk = meta[3]
print(f"nlvl={nlvl} nblk={nblk} indshift={meta[1]}")
for i in range(min(nblk, 2)):
    cbp = M.decode_blkptr(meta, 64 + i * 128)
    for j, (a, v, o, g) in enumerate(cbp["dva"]):
        if a:
            print(f"  L1[{i}] DVA[{j}]: asize={a:#x} vdev={v} offset=0x{o:x}")
            cphys = o + M.LABEL_START
            print(f"    leg_0: {legs[0].raw[cphys:cphys+16].hex(' ')}")
            if legs[1] is not None:
                print(f"    leg_1: {legs[1].raw[cphys:cphys+16].hex(' ')}")
            if legs[2] is not None:
                print(f"    add_0: {legs[2].raw[cphys:cphys+16].hex(' ')}")
