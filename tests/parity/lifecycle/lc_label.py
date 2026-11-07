#!/usr/bin/env python3
"""lc_label.py — decode the vdev label config nvlist (XDR-encoded, big-endian)
from a raw vdev image.

Format (matches oxidefs-nvpair `pack_xdr`/`unpack_xdr` and the Klaras fork
`vdev_label.c` `nvlist_pack(..., NV_ENCODE_XDR, ...)`):
  nvs_header : u8 enc, u8 endian, u8, u8        (enc = 1 = NV_ENCODE_XDR)
  nvl_version: u32 (0)
  nvl_nvflag : u32 (1 = NV_UNIQUE_NAME)
  pair*      : each = encode_len u32, decode_len u32, then body
  terminator : encode_len u32 (0), decode_len u32 (0)
pair body:
  name_len u32 | name (padded to 4) | dtype u32 | nelem u32 | value
value by dtype (DATA_TYPE_*):
  INT64(7)/UINT64(8)/HRTIME(18)/DOUBLE(27) : 8 bytes
  UINT32(6)/INT32(5)/... scalar u32       : 4 bytes
  STRING(9)    : u32 len | bytes (pad 4)
  NVLIST(19)   : nested nvlist body (version, nvflag, pairs, terminator)
  arrays       : u32 nelem | nelem * elem
The config nvlist is at label-0 offset 0x4000 (8K pad + 8K bootenv).
"""
import struct
import sys

LABEL0_CONFIG = 0x4000

DTYPE = {
    -1: "DONT", 0: "UNKN", 1: "BOOL", 2: "BYTE", 3: "I16", 4: "U16",
    5: "I32", 6: "U32", 7: "I64", 8: "U64", 9: "STR", 10: "BYTEA",
    11: "I16A", 12: "U16A", 13: "I32A", 14: "U32A", 15: "I64A", 16: "U64A",
    17: "STRA", 18: "HRTIME", 19: "NVL", 20: "NVLARR", 21: "BOOLVAL",
    22: "I8", 23: "U8", 24: "BOOLA", 25: "I8A", 26: "U8A", 27: "F64",
}


class R:
    def __init__(self, b, off=0):
        self.b = b
        self.off = off

    def u32(self):
        v = struct.unpack_from(">I", self.b, self.off)[0]
        self.off += 4
        return v

    def u64(self):
        v = struct.unpack_from(">Q", self.b, self.off)[0]
        self.off += 8
        return v

    def bytes_(self, n):
        v = self.b[self.off:self.off + n]
        self.off += n
        return v

    def pad4(self, n):
        p = (-n) % 4
        self.off += p


def read_value(r, dtype, nelem):
    if dtype in (7, 8, 18, 27):
        return ("num", r.u64())
    if dtype in (1, 2, 3, 4, 5, 6, 21, 22, 23):
        return ("num", r.u32())
    if dtype == 9:  # string
        ln = r.u32()
        s = r.bytes_(ln)
        r.pad4(ln)
        return ("str", s.decode("utf-8", "replace"))
    if dtype == 10:  # data
        return ("data", r.bytes_(nelem).hex())
    if dtype == 19:  # nested nvlist
        return ("nvl", read_nvlist_body(r))
    if dtype == 20:  # nvlist array
        out = [read_nvlist_body(r) for _ in range(nelem)]
        return ("nvlarr", out)
    if dtype in (11, 12, 13, 14, 15, 16, 24, 25, 26):  # scalar arrays
        width = 8 if dtype in (15, 16) else 4
        out = []
        for _ in range(nelem):
            out.append(struct.unpack_from(">I" if width == 4 else ">Q", r.b, r.off)[0])
            r.off += width
        return ("arr", out)
    if dtype == 17:  # string array
        out = []
        for _ in range(nelem):
            ln = r.u32()
            s = r.bytes_(ln)
            r.pad4(ln)
            out.append(s.decode("utf-8", "replace"))
        return ("starr", out)
    raise ValueError(f"unsupported dtype {dtype}")


def read_nvlist_body(r):
    r.u32()  # version
    r.u32()  # nvflag
    pairs = []
    while True:
        enc_len = r.u32()
        dec_len = r.u32()
        if dec_len == 0:
            break
        name_len = r.u32()
        name = r.bytes_(name_len).decode("utf-8", "replace")
        r.pad4(name_len)
        dtype = r.u32()
        nelem = r.u32()
        val = read_value(r, dtype, nelem)
        pairs.append((name, dtype, val))
    return pairs


def fmt_val(v, depth):
    kind = v[0]
    if kind == "num":
        x = v[1]
        return f"{x} (0x{x:x})"
    if kind == "str":
        return f"'{v[1]}'"
    if kind == "data":
        return f"<data {v[1]}>"
    if kind == "arr":
        return "[" + ", ".join(str(e) for e in v[1]) + "]"
    if kind == "starr":
        return "[" + ", ".join(repr(e) for e in v[1]) + "]"
    if kind in ("nvl", "nvlarr"):
        return "<nvlist>"


def show(pairs, base_path="", depth=0):
    for name, dtype, val in pairs:
        pad = "  " * depth
        tname = DTYPE.get(dtype, f"?{dtype}")
        kind = val[0]
        if kind == "nvl":
            print(f"{pad}{base_path}/{name} = <nvlist>")
            show(val[1], base_path + "/" + name, depth + 1)
        elif kind == "nvlarr":
            print(f"{pad}{base_path}/{name} = <nvlist-array[{len(val[1])}]>")
            for i, sub in enumerate(val[1]):
                print(f"{pad}  [{i}]")
                show(sub, base_path + f"/{name}[{i}]", depth + 2)
        else:
            print(f"{pad}{base_path}/{name} = {fmt_val(val, depth)}  [{tname}]")


def main():
    path = sys.argv[1]
    with open(path, "rb") as f:
        data = f.read()
    r = R(data, LABEL0_CONFIG)
    enc = data[LABEL0_CONFIG]
    print(f"nvs_header enc={enc} (1=XDR) endian={data[LABEL0_CONFIG+1]}")
    if enc != 1:
        print("!! not XDR-encoded; this decoder only handles XDR")
        return
    pairs = read_nvlist_body(r)
    print(f"== pool config nvlist @ 0x4000: {len(pairs)} pairs ==")
    show(pairs)


if __name__ == "__main__":
    main()
