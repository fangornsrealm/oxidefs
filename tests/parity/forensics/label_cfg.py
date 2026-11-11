#!/usr/bin/env python3
"""label_cfg.py — robust decoder for the Klaras-fork XDR nvlist vdev-label
config (label-0 @ 0x4000). Walks the whole tree (root -> children -> ...).

Format (nvpair.c:3205-3223, nvs_xdr_nvp_op:3352, nvs_embedded:2528):
  TOP header : enc(4) | nvl_version(4) | nvl_nvflag(4)   = 12 B
  nested nvl : nvl_version(4) | nvl_nvflag(4)            = 8 B
  pair       : enc_size(4) | dec_size(4) | name_len(4) |
               name_data(align4(len+1)) | dtype(4) | nelem(4) | value
  enc_size   = TOTAL pair bytes (incl. the enc_size field itself)
  terminator : enc_size=0, dec_size=0   (each nvlist ends with one)
"""
import struct
import sys

DTYPE = {
    -1: "DONTCARE", 0: "UNKNOWN", 1: "BOOL", 2: "BYTE", 3: "I16", 4: "U16",
    5: "I32", 6: "U32", 7: "I64", 8: "U64", 9: "STRING", 10: "BYTEA",
    11: "I16A", 12: "U16A", 13: "I32A", 14: "U32A", 15: "I64A", 16: "U64A",
    17: "STRA", 18: "HRTIME", 19: "NVLIST", 20: "NVLIST_ARRAY", 21: "BOOLVAL",
    22: "I8", 23: "U8", 24: "BOOLA", 25: "I8A", 26: "U8A", 27: "F64",
}

INTEREST = {
    "metaslab_array", "metaslab_shift", "nonallocating", "guid", "guid_sum",
    "top_guid", "type", "asize", "ashift", "min_alloc", "max_alloc",
    "state", "txg", "name", "version", "pool_guid", "hostid", "path",
    "is_log", "logicalsize",
}


def u32(b, o):
    return struct.unpack_from(">I", b, o)[0]


def u64(b, o):
    return struct.unpack_from(">Q", b, o)[0]


def align4(n):
    return (n + 3) & ~3


def read_scalar(b, off, dtype, nelem):
    if dtype in (7, 8, 18, 27):
        v = u64(b, off)
        return f"{v} (0x{v:x})"
    if dtype in (1, 2, 3, 4, 5, 6, 21, 22, 23):
        v = u32(b, off)
        return f"{v} (0x{v:x})"
    if dtype == 9:  # string
        ln = u32(b, off)
        s = b[off + 4:off + 4 + ln].decode("utf-8", "replace")
        return f"'{s}'"
    if dtype == 10:
        return f"<{nelem} bytes> {b[off:off + nelem].hex()}"
    if dtype in (11, 12, 13, 14, 15, 16):
        w = 8 if dtype in (15, 16) else 4
        vals = [(u64(b, off + i * w) if w == 8 else u32(b, off + i * w))
                for i in range(nelem)]
        return "[" + ", ".join(hex(x) for x in vals) + "]"
    if dtype == 17:  # string array
        o = off
        out = []
        for _ in range(nelem):
            ln = u32(b, o)
            out.append(b[o + 4:o + 4 + ln].decode("utf-8", "replace"))
            o += 4 + ln + align4(ln)
        return "[" + ", ".join(repr(x) for x in out) + "]"
    return f"<? dtype={dtype}>"


def walk_pairs(b, off, hard_end, depth):
    """Walk sibling pairs from off..hard_end. Stops at a (0,0) terminator or
    hard_end. Returns the offset where it stopped."""
    pad = "  " * depth
    while off + 8 <= hard_end:
        enc_size = u32(b, off)
        dec_size = u32(b, off + 4)
        if enc_size == 0 and dec_size == 0:
            return off + 8  # consumed the terminator
        if enc_size < 8 or off + enc_size > hard_end:
            print(pad + f"!! bad enc_size={enc_size} at off={off:#x} (hard_end={hard_end:#x})")
            return hard_end
        pair_end = off + enc_size
        o2 = off + 8
        name_len = u32(b, o2)
        name = b[o2 + 4:o2 + 4 + name_len].decode("utf-8", "replace")
        name_data = align4(name_len)
        if o2 + 4 + name_data + 8 > pair_end:
            print(pad + f"!! bad name_len={name_len} name={name!r}")
            off = pair_end
            continue
        dtype = u32(b, o2 + 4 + name_data)
        nelem = u32(b, o2 + 8 + name_data)
        val_off = o2 + 12 + name_data
        mark = "   <== interesting" if name in INTEREST else ""
        if dtype == 19:  # single nvlist
            print(f"{pad}{name}  <nvlist>{mark}")
            walk_pairs(b, val_off + 8, pair_end, depth + 1)
        elif dtype == 20:  # nvlist array — each element terminated
            print(f"{pad}{name}  <nvlist-array[{nelem}]>{mark}")
            o = val_off
            for i in range(nelem):
                if o + 8 > pair_end:
                    print(pad + "    !! array ran past pair_end")
                    break
                print(f"{pad}  [{i}]")
                o = walk_pairs(b, o + 8, pair_end, depth + 2)
        else:
            val = read_scalar(b, val_off, dtype, nelem)
            print(f"{pad}{name} = {val}   [{DTYPE.get(dtype, '?%d' % dtype)}]{mark}")
        off = pair_end
    return off


def main():
    path = sys.argv[1]
    with open(path, "rb") as f:
        b = f.read()
    base = 0x4000
    enc = u32(b, base)
    ver = u32(b, base + 4)
    flag = u32(b, base + 8)
    print(f"# label config @ 0x4000: enc=0x{enc:08x} version={ver} nvflag=0x{flag:x}")
    walk_pairs(b, base + 12, len(b), 0)


if __name__ == "__main__":
    main()
