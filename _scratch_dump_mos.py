#!/usr/bin/env python3
"""Dump the MOS structure of a ZFS pool image (ground-truth template)."""
import struct, sys

PATH = sys.argv[1] if len(sys.argv) > 1 else "/tmp/zfsref.img"
data = open(PATH, "rb").read()
PSIZE = len(data)
LABEL_SIZE = 256 * 1024
PAD = 8 * 1024; BOOTENV = 8 * 1024; PHYS = 112 * 1024
UBRING = 128 * 1024; UB_SIZE = 1024; UB_SLOTS = UBRING // UB_SIZE
DATA_START = 4 * 1024 * 1024  # VDEV_LABEL_START_SIZE

def vdev_label_offset(idx, psize):
    return idx * LABEL_SIZE if idx < 2 else psize - (4 - idx) * LABEL_SIZE

def parse_dva(w0, w1):
    asize = (w0 & 0xFFFFFF) << 9
    vdev  = (w0 >> 32) & 0xFFFFFF
    offset= (w1 & 0x7FFFFFFFFFFFFFFF) << 9
    gang  = (w1 >> 63) & 1
    return vdev, offset, asize, gang

def parse_blkptr(bp):
    dvas=[]
    for i in range(3):
        w0 = struct.unpack_from("<Q", bp, i*16)[0]
        w1 = struct.unpack_from("<Q", bp, i*16+8)[0]
        dvas.append(parse_dva(w0,w1))
    prop   = struct.unpack_from("<Q", bp, 48)[0]
    prop2  = struct.unpack_from("<Q", bp, 56)[0]
    pad    = struct.unpack_from("<Q", bp, 64)[0]
    bl     = struct.unpack_from("<Q", bp, 72)[0]
    bh     = struct.unpack_from("<Q", bp, 80)[0]
    fill   = struct.unpack_from("<Q", bp, 88)[0]
    birth  = bl | (bh << 64)
    return dvas, prop, prop2, birth, fill

def read_ub(label_off, slot):
    off = label_off + PAD + BOOTENV + PHYS + slot*UB_SIZE
    ub  = data[off:off+UB_SIZE]
    magic = struct.unpack_from("<Q", ub, 0)[0]
    if magic != 0x00bab10c: return None
    version, txg, guid_sum, ts = struct.unpack_from("<4Q", ub, 8)
    return off, version, txg, guid_sum, ts, ub[40:40+128]

best=None
for idx in range(4):
    loff = vdev_label_offset(idx, PSIZE)
    for slot in range(UB_SLOTS):
        r = read_ub(loff, slot)
        if not r: continue
        off, ver, txg, gs, ts, rbp = r
        dvas, prop, prop2, birth, fill = parse_blkptr(rbp)
        if idx==0:
            print(f"lb[{idx}] slot{slot} txg={txg} ver={ver} birth={birth} fill={fill} "
                  f"dva0={dvas[0]}")
        if best is None or txg>best[0]: best=(txg,off,rbp)
txg,off,rbp=best
dvas,prop,prop2,birth,fill=parse_blkptr(rbp)
vdev,offset,asize,gang=dvas[0]
abs_off = DATA_START + offset
print(f"\nBEST txg={txg} mos dnode-set: vdev={vdev} rel_offset=0x{offset:x} asize=0x{asize:x}")
print(f"  absolute offset=0x{abs_off:x} size=0x{asize:x} birth={birth} fill={fill}")
blk = data[abs_off:abs_off+asize]
print(f"  size=0x{asize:x}; first 96 bytes: {blk[:96].hex()}")
