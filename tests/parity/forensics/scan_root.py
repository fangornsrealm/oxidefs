#!/usr/bin/env python3
"""scan_root.py — for each ub rootbp DVA slot, find which leg file holds a
valid (decompressable, OSMAGIC-carrying) os_phys root block."""
import struct
import sys

import os
sys.path.insert(0, os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "lifecycle")))
import lc_mos as M  # noqa: E402
from decode_mos import lz4_decompress as py_lz4  # noqa: E402

OSMAGIC = 0x2FAF2FAB
pool = sys.argv[1]
names = ["leg_0", "leg_1", "leg_add_0", "leg_add_1"]
legs = []
for n in names:
    try:
        legs.append((n, M.Image(f"{pool}/{n}.img").data))
    except FileNotFoundError:
        pass

img0 = M.Image(f"{pool}/leg_0.img")
ub_off, txg = M.find_uberblock(img0)
ub = img0.read(ub_off, 1024)
rootbp = M.decode_blkptr(ub, 40)
print(f"{pool}  uber txg={txg}")
for i, (a, v, o, g) in enumerate(rootbp["dva"]):
    if a == 0:
        continue
    phys = o + M.LABEL_START
    print(f"\nDVA[{i}]: vdev={v} asize={a:#x} offset=0x{o:x} phys=0x{phys:x}")
    for n, data in legs:
        raw = data[phys:phys + max(a, 4096)]
        if len(raw) < a:
            print(f"  {n}: (short)")
            continue
        if a == rootbp["lsize"]:
            head = raw[:8]
        else:
            bufsiz = struct.unpack_from(">I", raw, 0)[0]
            try:
                dec = py_lz4(raw[4:4 + bufsiz], rootbp["lsize"])
                head = dec[:8]
            except Exception as e:
                print(f"  {n}: lz4 fail ({e}); bufsiz={bufsiz:#x} raw={raw[:8].hex(' ')}")
                continue
        magic = struct.unpack_from("<I", head, 0)[0]
        mark = "  <-- OSMAGIC" if magic == OSMAGIC else ""
        print(f"  {n}: head={head.hex(' ')} u32={magic:#x}{mark}")
