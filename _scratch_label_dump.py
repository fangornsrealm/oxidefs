#!/usr/bin/env python3
"""Scratch: dump the raw v2 label (vp_nvlist XDR) + uberblock ring of a device."""
import struct, sys

PATH = sys.argv[1] if len(sys.argv) > 1 else "/tmp/fresh.img"
LABEL_IDX = int(sys.argv[2]) if len(sys.argv) > 2 else 0
data = open(PATH, "rb").read()
PSIZE = len(data)
LABEL_SIZE = 256 * 1024
PAD = 8 * 1024
PHYS = 112 * 1024
ZBT = 40
UBRING = 128 * 1024
UB_SIZE = 1024  # max slot; actual slots depend on ashift

def label_offset(idx):
    return idx * LABEL_SIZE if idx < 2 else PSIZE - (4 - idx) * LABEL_SIZE

lo = label_offset(LABEL_IDX)
nv_start = lo + PAD + PAD  # vl_pad1 + vl_be
nv = data[nv_start : nv_start + PHYS - ZBT]

MAGIC = 0x117B201C
magic, flags, count = struct.unpack_from("<III", nv, 0)
assert magic == MAGIC, hex(magic)
print(f"label[{LABEL_IDX}] nvlist: flags={flags} pairs={count}")

# nvpair_t: char name[16]; u64 hash; u32 type; u32 name_len; u32 size; u64 data_offset
pairs = []
off = 12
for i in range(count):
    name = nv[off:off+16].split(b"\0")[0].decode()
    h, t, nl, sz, doff = struct.unpack_from("<QIIII", nv, off+16)
    pairs.append((name, t, sz, doff))
    off += 16 + 8 + 4 + 4 + 4 + 8

TYPE = {0: "nil", 1: "boolean", 2: "uint8", 3: "int8", 4: "uint16", 5: "int16",
        6: "uint32", 7: "int32", 8: "uint64", 9: "int64", 10: "double",
        11: "string", 12: "nvlist", 13: "nvlist_array", 14: "uint64_array",
        15: "int64_array"}

def show(nvbuf, base, pairs, indent):
    for name, t, sz, doff in pairs:
        p = base + doff
        if t == 11:  # string
            s = nvbuf[p:p+sz]
            print(f"{' '*indent}{name}: {s!r}")
        elif t == 8:
            print(f"{' '*indent}{name}: {struct.unpack_from('<Q', nvbuf, p)[0]}")
        elif t == 12:  # nested nvlist
            print(f"{' '*indent}{name}: [nvlist]")
            m, f, c = struct.unpack_from("<III", nvbuf, p)
            assert m == MAGIC, (name, hex(m))
            off2 = p + 12
            sub = []
            for i in range(c):
                sname = nvbuf[off2:off2+16].split(b"\0")[0].decode()
                hh, tt, nn, ss, dd = struct.unpack_from("<QIIII", nvbuf, off2+16)
                sub.append((sname, tt, ss, dd))
                off2 += 16 + 8 + 4 + 4 + 4 + 8
            show(nvbuf, p, sub, indent + 2)
        else:
            print(f"{' '*indent}{name}: <{TYPE.get(t, t)} size={sz}>")

show(nv, 0, pairs, 0)

print("\n--- uberblock ring (ashift 9 => 1KiB slots) ---")
ring_start = lo + PAD + PAD + (PHYS - ZBT)
for slot in range(UBRING // UB_SIZE):
    ub = data[ring_start + slot*UB_SIZE : ring_start + slot*UB_SIZE + 216]
    magic = struct.unpack_from("<Q", ub, 0)[0]
    if magic != 0x00bab10c:
        continue
    version, txg, gs, ts = struct.unpack_from("<4Q", ub, 8)
    swver, mmp_magic = struct.unpack_from("<2Q", ub, 8+4*8)
    rootbp = ub[40:40+128]
    dva0_w0, dva0_w1 = struct.unpack_from("<2Q", rootbp, 0)
    print(f"slot {slot}: ver={version} txg={txg} guid_sum=0x{gs:x} ts={ts} "
          f"swver={swver} mmp_magic=0x{mmp_magic:x} "
          f"rootbp_dva0_w0=0x{dva0_w0:016x} w1=0x{dva0_w1:016x}")
